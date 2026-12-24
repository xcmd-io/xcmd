use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_config::BehaviorVersion;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, EncodingType};
use aws_sdk_s3::Client;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::sync::{mpsc, Mutex, OnceCell};
use xcmd_protocol::{
    ask, code, root, Choice, Entry, ItemInfo, Kind, NameRules, Request, Response, Root, Value, UploadProgress};

use crate::{paths, send, Answer, Job, Writes};

pub mod props;

pub struct StagedWrite {
    path: String,
    size: u64,
    revision: Option<String>,
    received: u64,
    file: std::fs::File,
}

pub(crate) fn stage_write(
    writes: &Writes,
    id: u64,
    path: String,
    size: u64,
    revision: Option<String>,
) -> Result<(), Failure> {
    let mut writes = writes
        .lock()
        .map_err(|_| Failure::other("Write staging failed"))?;
    if writes.remove(&id).is_some() {
        return Err(Failure::other("Write transaction ID is already in use"));
    }
    const MAX_S3_SIZE: u64 = 5 * 1024 * 1024 * 1024 * 1024;
    if size > MAX_S3_SIZE {
        return Err(Failure::other("Object exceeds the maximum S3 object size"));
    }
    let (_, _, prefix) = location(&path)?;
    if prefix.strip_suffix('/').is_none_or(str::is_empty) {
        return Err(Failure::new(code::INVALID_PATH, "A bucket is not a file"));
    }
    if revision.as_deref() == Some("") {
        return Err(Failure::other("A revision must not be empty"));
    }
    let file =
        tempfile::tempfile().map_err(|e| Failure::other(format!("Cannot stage S3 write: {e}")))?;
    writes.insert(
        id,
        StagedWrite {
            path,
            size,
            revision,
            received: 0,
            file,
        },
    );
    Ok(())
}

pub(crate) fn stage_chunk(
    writes: &Writes,
    target: u64,
    offset: u64,
    data: &str,
) -> Result<u64, Failure> {
    let mut writes = writes
        .lock()
        .map_err(|_| Failure::other("Write staging failed"))?;
    let mut stage = writes
        .remove(&target)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?;
    let limit = xcmd_protocol::MAX_WRITE_BYTES as usize;
    if data.len() > limit.div_ceil(3) * 4 {
        return Err(Failure::other("Write chunk is too large"));
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| Failure::other("Invalid write chunk encoding"))?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err(Failure::other("Invalid write chunk size"));
    }
    let end = offset
        .checked_add(bytes.len() as u64)
        .filter(|end| offset == stage.received && *end <= stage.size)
        .ok_or_else(|| Failure::other("Invalid write chunk offset or length"))?;
    stage.file.write_all(&bytes).map_err(|error| Failure::other(format!("Cannot stage S3 write: {error}")))?;
    stage.received = end;
    writes.insert(target, stage);
    Ok(end)
}

fn take_write(writes: &Writes, target: u64) -> Result<StagedWrite, Failure> {
    let mut writes = writes
        .lock()
        .map_err(|_| Failure::other("Write staging failed"))?;
    let stage = writes
        .remove(&target)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?;
    let mut stage = stage;
    if stage.received != stage.size {
        return Err(Failure::other("Write transaction is incomplete"));
    }
    stage
        .file
        .flush()
        .map_err(|e| Failure::other(format!("Cannot flush staged S3 write: {e}")))?;
    Ok(stage)
}

pub(crate) fn abort_write(writes: &Writes, target: u64) -> Result<(), Failure> {
    writes
        .lock()
        .map_err(|_| Failure::other("Write staging failed"))?
        .remove(&target)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?;
    Ok(())
}

pub struct Failure {
    code: Option<&'static str>,
    message: String,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
        }
    }

    fn other(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    pub fn response(self, id: u64) -> Response {
        Response::Error {
            id,
            message: self.message,
            code: self.code.map(str::to_owned),
        }
    }
}

fn sdk_error<E: ProvideErrorMetadata + fmt::Display + fmt::Debug>(error: SdkError<E>) -> Failure {
    let status = error
        .raw_response()
        .map(|response| response.status().as_u16());
    let details = error.as_service_error();
    let code = match (status, details.and_then(ProvideErrorMetadata::code)) {
        (_, Some("AccessDenied" | "InvalidAccessKeyId" | "SignatureDoesNotMatch"))
        | (Some(403), _) => Some(code::ACCESS_DENIED),
        (_, Some("NoSuchBucket" | "NoSuchKey" | "NotFound")) | (Some(404), _) => {
            Some(code::NOT_FOUND)
        }
        (_, Some("PreconditionFailed" | "ConditionalRequestConflict")) | (Some(409 | 412), _) => {
            Some(code::EXISTS)
        }
        _ => None,
    };
    let message = details
        .and_then(ProvideErrorMetadata::message)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{error}"));
    Failure {
        code,
        message: format!("S3: {message}"),
    }
}

pub type Clients = Arc<Mutex<HashMap<String, Arc<OnceCell<Client>>>>>;

async fn profiles() -> Result<Vec<String>, Failure> {
    let mut names: Vec<_> = profile_set().await?.profiles().map(str::to_owned).collect();
    names.sort();
    Ok(names)
}

#[allow(deprecated)]
async fn profile_set() -> Result<aws_config::profile::ProfileSet, Failure> {
    aws_config::profile::parser::load(
        &aws_types::os_shim_internal::Fs::real(),
        &aws_types::os_shim_internal::Env::real(),
        &aws_config::profile::profile_file::ProfileFiles::default(),
        None,
    )
    .await
    .map_err(|error| Failure::other(format!("Cannot load AWS profiles: {error}")))
}

/// The top level's rows: each profile with its Region and Endpoint, as the
/// client will use them (the environment wins over the profile).
#[allow(deprecated)]
async fn profile_rows() -> Result<Vec<Entry>, Failure> {
    let set = profile_set().await?;
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let mut names: Vec<_> = set.profiles().map(str::to_owned).collect();
    names.sort();
    Ok(names
        .into_iter()
        .map(|name| {
            let profile = set.get_profile(&name);
            let get = |key: &str| profile.and_then(|p| p.get(key)).map(str::to_owned);
            let region = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")).or_else(|| get("region"));
            let endpoint = env("XCMD_S3_ENDPOINT")
                .or_else(|| env("AWS_ENDPOINT_URL_S3"))
                .or_else(|| env("AWS_ENDPOINT_URL"))
                .or_else(|| get("endpoint_url"));
            let text = |v: Option<String>| v.map_or(Value::Null, Value::Text);
            Entry {
                values: vec![text(region), text(endpoint)],
                ..directory(paths::profile_component(&name))
            }
        })
        .collect())
}

async fn client(clients: &Clients, path: &str) -> Result<Client, Failure> {
    let component = paths::profile(path)
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "An AWS profile is required"))?;
    let profile =
        paths::profile_name(component).map_err(|error| Failure::new(code::INVALID_PATH, error))?;
    let cell = {
        let mut clients = clients.lock().await;
        clients.entry(profile.clone()).or_default().clone()
    };
    let value = cell
        .get_or_try_init(|| async {
            if !profiles().await?.contains(&profile) {
                return Err(Failure::new(
                    code::NOT_FOUND,
                    format!("AWS profile {profile:?} was not found"),
                ));
            }
            let config = aws_config::defaults(BehaviorVersion::latest())
                .profile_name(&profile)
                .load()
                .await;
            if config.region().is_none() {
                return Err(Failure::other(
                    "S3 region is not configured; set AWS_REGION or an AWS profile region",
                ));
            }
            let provider_config = aws_config::provider_config::ProviderConfig::without_region()
                .with_region(config.region().cloned())
                .with_behavior_version(Some(BehaviorVersion::latest()));
            let credentials = aws_config::profile::ProfileFileCredentialsProvider::builder()
                .configure(&provider_config)
                .profile_name(&profile)
                .build();
            let mut builder =
                aws_sdk_s3::config::Builder::from(&config).credentials_provider(credentials);
            if let Ok(endpoint) = std::env::var("XCMD_S3_ENDPOINT") {
                if endpoint.is_empty() {
                    return Err(Failure::other("XCMD_S3_ENDPOINT must not be empty"));
                }
                builder = builder.endpoint_url(endpoint).force_path_style(true);
            } else if std::env::var_os("AWS_ENDPOINT_URL_S3").is_some()
                || std::env::var_os("AWS_ENDPOINT_URL").is_some()
            {
                builder = builder.force_path_style(true);
            }
            Ok(Client::from_conf(builder.build()))
        })
        .await?;
    Ok(value.clone())
}

async fn cancellable<T>(
    job: &Job,
    operation: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    job.check()?;
    tokio::select! {
        result = operation => {
            job.check()?;
            result
        },
        _ = job.notify.notified() => {
            job.check()?;
            Err(Failure::new(code::CANCELLED, "Cancelled"))
        }
    }
}

fn done(id: u64, path: Option<String>, parent: Option<String>, name: Option<String>) {
    send(Response::Done {
        id,
        path,
        parent,
        name,
    });
}

fn directory(name: String) -> Entry {
    Entry {
        name,
        kind: Kind::Dir,
        hidden: false,
        link: false,
        values: vec![],
    }
}

fn file(name: String, size: Option<i64>, modified: Option<i64>) -> Entry {
    Entry {
        name,
        kind: Kind::File,
        hidden: false,
        link: false,
        values: vec![
            size.map_or(Value::Null, Value::Int),
            modified.map_or(Value::Null, Value::Int),
        ],
    }
}

fn checked_name(name: &str) -> Result<(), Failure> {
    NameRules::basic("/")
        .check(name)
        .map_err(|message| Failure::new(code::INVALID_NAME, message))
}

fn object_name(name: &str) -> Result<(), Failure> {
    checked_name(name).map_err(|_| {
        Failure::other(format!(
        "S3 contains a key component {name:?} that cannot be represented as a folder or item name"
    ))
    })
}

fn decode_key(value: &str) -> Result<String, Failure> {
    urlencoding::decode(value)
        .map(|s| s.into_owned())
        .map_err(|error| Failure::other(format!("S3 returned an invalid encoded key: {error}")))
}

async fn buckets(client: &Client, job: &Job) -> Result<Vec<String>, Failure> {
    let mut token = None;
    let mut tokens = HashSet::new();
    let mut result = Vec::new();
    loop {
        job.check()?;
        let page = cancellable(job, async {
            client
                .list_buckets()
                .max_buckets(1000)
                .set_continuation_token(token.clone())
                .send()
                .await
                .map_err(sdk_error)
        })
        .await?;
        for bucket in page.buckets() {
            let name = bucket
                .name()
                .ok_or_else(|| Failure::other("S3 returned a bucket without a name"))?;
            object_name(name)?;
            result.push(name.to_owned());
        }
        let Some(next) = page.continuation_token().map(str::to_owned) else {
            return Ok(result);
        };
        if !tokens.insert(next.clone()) {
            return Err(Failure::other(
                "S3 returned a repeated bucket continuation token",
            ));
        }
        token = Some(next);
    }
}

async fn bucket_client(client: &Client, job: &Job, bucket: &str) -> Result<Client, Failure> {
    let response = cancellable(job, async {
        Ok(client.head_bucket().bucket(bucket).send().await)
    })
    .await?;
    let region = match response {
        Ok(response) => response.bucket_region().map(str::to_owned),
        Err(error) => {
            let region = error
                .raw_response()
                .and_then(|r| r.headers().get("x-amz-bucket-region"))
                .map(str::to_owned);
            if region.is_none() {
                return Err(sdk_error(error));
            }
            region
        }
    };
    match region {
        Some(region) if client.config().region().map(|r| r.as_ref()) != Some(region.as_str()) => {
            let config = client
                .config()
                .to_builder()
                .region(aws_sdk_s3::config::Region::new(region))
                .build();
            Ok(Client::from_conf(config))
        }
        _ => Ok(client.clone()),
    }
}

async fn list(
    clients: &Clients,
    job: &Job,
    id: u64,
    path: &str,
    base: Option<&str>,
) -> Result<(), Failure> {
    let path = paths::normalize(path, base)
        .map_err(|message| Failure::new(code::INVALID_PATH, message))?;
    let parent = paths::parent(&path);
    send(Response::Location {
        id,
        path: path.clone(),
        parent: parent.clone(),
        layout: None,
    });
    if path.is_empty() {
        let items = profile_rows().await?;
        send(Response::Items { id, items });
        done(id, Some(path), parent, None);
        return Ok(());
    }
    let client = &cancellable(job, client(clients, &path)).await?;
    if let Some((bucket, prefix)) = paths::bucket_prefix(&path) {
        let client = &bucket_client(client, job, bucket).await?;
        let mut token = None;
        let mut tokens = HashSet::new();
        let mut found = prefix.is_empty();
        let mut names = HashMap::<String, Kind>::new();
        loop {
            job.check()?;
            let page = cancellable(job, async {
                client
                    .list_objects_v2()
                    .bucket(bucket)
                    .prefix(&prefix)
                    .delimiter("/")
                    .encoding_type(EncodingType::Url)
                    .set_continuation_token(token.clone())
                    .send()
                    .await
                    .map_err(sdk_error)
            })
            .await?;
            let mut items = Vec::new();
            for common in page.common_prefixes() {
                let key = decode_key(
                    common
                        .prefix()
                        .ok_or_else(|| Failure::other("S3 returned a prefix without a name"))?,
                )?;
                let name = key
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix('/'))
                    .ok_or_else(|| {
                        Failure::other(format!("S3 returned an unexpected prefix {key:?}"))
                    })?;
                object_name(name)?;
                found = true;
                if names
                    .insert(name.to_owned(), Kind::Dir)
                    .is_some_and(|kind| kind != Kind::Dir)
                {
                    return Err(Failure::other(format!(
                        "S3 has both an object and a folder named {name:?}"
                    )));
                }
                items.push(directory(name.to_owned()));
            }
            for object in page.contents() {
                let key = decode_key(
                    object
                        .key()
                        .ok_or_else(|| Failure::other("S3 returned an object without a key"))?,
                )?;
                found = true;
                if key == prefix {
                    continue;
                }
                let name = key.strip_prefix(&prefix).ok_or_else(|| {
                    Failure::other(format!("S3 returned an unexpected key {key:?}"))
                })?;
                object_name(name)?;
                if names
                    .insert(name.to_owned(), Kind::File)
                    .is_some_and(|kind| kind != Kind::File)
                {
                    return Err(Failure::other(format!(
                        "S3 has both an object and a folder named {name:?}"
                    )));
                }
                items.push(file(
                    name.to_owned(),
                    object.size(),
                    object.last_modified().map(|t| t.secs()),
                ));
            }
            if !items.is_empty() {
                send(Response::Items { id, items });
            }
            if !page.is_truncated().unwrap_or(false) {
                break;
            }
            let next = page
                .next_continuation_token()
                .map(str::to_owned)
                .ok_or_else(|| {
                    Failure::other("S3 omitted a continuation token for a truncated listing")
                })?;
            if !tokens.insert(next.clone()) {
                return Err(Failure::other(
                    "S3 returned a repeated object continuation token",
                ));
            }
            token = Some(next);
        }
        if !found {
            return Err(Failure::new(code::NOT_FOUND, "S3 folder not found"));
        }
    } else {
        let items = buckets(client, job)
            .await?
            .into_iter()
            .map(directory)
            .collect();
        send(Response::Items { id, items });
    }
    job.check()?;
    done(id, Some(path), parent, None);
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Object {
    key: String,
    etag: String,
    size: i64,
    /// Last modified (Unix seconds).
    modified: Option<i64>,
}

impl Object {
    /// It as a question about it shows it.
    fn info(&self) -> ItemInfo {
        ItemInfo { is_dir: false, size: u64::try_from(self.size).ok(), modified: self.modified }
    }
}

enum Item {
    File(Object),
    Folder(Vec<Object>),
}

fn object(key: String, etag: Option<&str>, size: Option<i64>, modified: Option<i64>) -> Result<Object, Failure> {
    let etag = etag.ok_or_else(|| Failure::other(format!("S3 omitted the ETag for {key:?}")))?;
    let size = size
        .filter(|size| *size >= 0)
        .ok_or_else(|| Failure::other(format!("S3 omitted the size for {key:?}")))?;
    Ok(Object {
        key,
        etag: etag.to_owned(),
        size,
        modified,
    })
}

async fn head(
    client: &Client,
    job: &Job,
    bucket: &str,
    key: &str,
) -> Result<Option<Object>, Failure> {
    let response = cancellable(job, async {
        Ok(client.head_object().bucket(bucket).key(key).send().await)
    })
    .await?;
    match response {
        Ok(info) => Ok(Some(object(
            key.to_owned(),
            info.e_tag(),
            info.content_length(),
            info.last_modified().map(|t| t.secs()),
        )?)),
        Err(error)
            if error
                .raw_response()
                .is_some_and(|r| r.status().as_u16() == 404) =>
        {
            Ok(None)
        }
        Err(error) => Err(sdk_error(error)),
    }
}

async fn objects(
    client: &Client,
    job: &Job,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<Object>, Failure> {
    let mut objects = Vec::new();
    let mut token = None;
    let mut tokens = HashSet::new();
    loop {
        job.check()?;
        let page = cancellable(job, async {
            client
                .list_objects_v2()
                .bucket(bucket)
                .prefix(prefix)
                .encoding_type(EncodingType::Url)
                .set_continuation_token(token.clone())
                .send()
                .await
                .map_err(sdk_error)
        })
        .await?;
        for item in page.contents() {
            let key = decode_key(
                item.key()
                    .ok_or_else(|| Failure::other("S3 returned an object without a key"))?,
            )?;
            if !key.starts_with(prefix) {
                return Err(Failure::other(format!(
                    "S3 returned an unexpected key {key:?}"
                )));
            }
            objects.push(object(key, item.e_tag(), item.size(), item.last_modified().map(|t| t.secs()))?);
        }
        if !page.is_truncated().unwrap_or(false) {
            return Ok(objects);
        }
        let next = page
            .next_continuation_token()
            .map(str::to_owned)
            .ok_or_else(|| {
                Failure::other("S3 omitted a continuation token for a truncated listing")
            })?;
        if !tokens.insert(next.clone()) {
            return Err(Failure::other(
                "S3 returned a repeated object continuation token",
            ));
        }
        token = Some(next);
    }
}

fn validate_folder(objects: &[Object], prefix: &str) -> Result<(), Failure> {
    let mut files = HashSet::new();
    let mut folders = HashSet::new();
    for object in objects {
        let relative = object.key.strip_prefix(prefix).ok_or_else(|| {
            Failure::other(format!("S3 returned an unexpected key {:?}", object.key))
        })?;
        if relative.is_empty() {
            continue;
        }
        let marker = relative.ends_with('/');
        let components: Vec<_> = relative
            .strip_suffix('/')
            .unwrap_or(relative)
            .split('/')
            .collect();
        for component in &components {
            object_name(component)?;
        }
        let mut path = String::new();
        for (index, component) in components.iter().enumerate() {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(component);
            if index + 1 < components.len() || marker {
                folders.insert(path.clone());
            } else {
                files.insert(path.clone());
            }
        }
    }
    if let Some(name) = files.intersection(&folders).next() {
        return Err(Failure::other(format!(
            "S3 has both an object and a folder named {name:?}"
        )));
    }
    Ok(())
}

async fn prefix_exists(
    client: &Client,
    job: &Job,
    bucket: &str,
    prefix: &str,
) -> Result<bool, Failure> {
    let response = cancellable(job, async {
        client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .max_keys(1)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    Ok(!response.contents().is_empty())
}

async fn probe(
    client: &Client,
    job: &Job,
    bucket: &str,
    key: &str,
) -> Result<(Option<Object>, bool), Failure> {
    job.check()?;
    let file = head(client, job, bucket, key).await?;
    let folder = prefix_exists(client, job, bucket, &format!("{key}/")).await?;
    if file.is_some() && folder {
        return Err(Failure::other(format!(
            "S3 has both an object and a folder named {key:?}"
        )));
    }
    Ok((file, folder))
}

async fn item_kind(
    client: &Client,
    job: &Job,
    bucket: &str,
    key: &str,
) -> Result<Option<Kind>, Failure> {
    let (file, folder) = probe(client, job, bucket, key).await?;
    Ok(if file.is_some() {
        Some(Kind::File)
    } else if folder {
        Some(Kind::Dir)
    } else {
        None
    })
}

async fn item(
    client: &Client,
    job: &Job,
    bucket: &str,
    key: &str,
) -> Result<Option<Item>, Failure> {
    let (file, is_folder) = probe(client, job, bucket, key).await?;
    if let Some(file) = file {
        Ok(Some(Item::File(file)))
    } else if is_folder {
        let prefix = format!("{key}/");
        let folder = objects(client, job, bucket, &prefix).await?;
        if folder.is_empty() {
            return Err(Failure::new(
                code::NOT_FOUND,
                format!("Folder {key:?} no longer exists"),
            ));
        }
        validate_folder(&folder, &prefix)?;
        Ok(Some(Item::Folder(folder)))
    } else {
        Ok(None)
    }
}

async fn validate_destination(
    client: &Client,
    job: &Job,
    bucket: &str,
    key: &str,
) -> Result<(), Failure> {
    job.check()?;
    let marker = key.ends_with('/');
    let name = key.strip_suffix('/').unwrap_or(key);
    for (index, _) in name.match_indices('/') {
        if head(client, job, bucket, &name[..index]).await?.is_some() {
            return Err(Failure::new(
                code::EXISTS,
                format!("An object blocks the folder {:?}", &name[..index]),
            ));
        }
    }
    if marker {
        if head(client, job, bucket, name).await?.is_some() {
            return Err(Failure::new(
                code::EXISTS,
                format!("An object blocks the folder {name:?}"),
            ));
        }
    } else {
        if prefix_exists(client, job, bucket, &format!("{name}/")).await? {
            return Err(Failure::new(
                code::EXISTS,
                format!("A folder already exists at {name:?}"),
            ));
        }
    }
    Ok(())
}

fn location(path: &str) -> Result<(String, String, String), Failure> {
    let path = paths::normalize(path, None)
        .map_err(|message| Failure::new(code::INVALID_PATH, message))?;
    let profile = paths::profile(&path)
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "An AWS profile is required"))?;
    paths::profile_name(profile).map_err(|error| Failure::new(code::INVALID_PATH, error))?;
    let (bucket, prefix) = paths::bucket_prefix(&path)
        .ok_or_else(|| Failure::new(code::UNSUPPORTED, "Bucket operations are not supported"))?;
    Ok((path.clone(), bucket.to_owned(), prefix))
}

async fn read(
    clients: &Clients,
    job: &Job,
    id: u64,
    path: &str,
    offset: u64,
    length: u64,
    revision: Option<&str>,
) -> Result<(), Failure> {
    if length > xcmd_protocol::MAX_READ_BYTES {
        return Err(Failure::other("Requested read is too large"));
    }
    if length == 0 && (offset != 0 || revision.is_some()) {
        return Err(Failure::other("Invalid metadata read"));
    }
    let (_, bucket, prefix) = location(path)?;
    let key = prefix
        .strip_suffix('/')
        .filter(|key| !key.is_empty())
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "A bucket is not a file"))?;
    let client = bucket_client(
        &cancellable(job, client(clients, path)).await?,
        job,
        &bucket,
    )
    .await?;
    let (size, revision, bytes) = if length == 0 {
        let object = head(&client, job, &bucket, key)
            .await?
            .ok_or_else(|| Failure::new(code::NOT_FOUND, "Object not found"))?;
        (object.size as u64, object.etag, Vec::new())
    } else {
        let revision = revision
            .filter(|r| !r.is_empty())
            .ok_or_else(|| Failure::other("A revision is required for a ranged read"))?;
        let end = offset
            .checked_add(length - 1)
            .ok_or_else(|| Failure::other("Read range is too large"))?;
        let mut response = cancellable(job, async {
            client
                .get_object()
                .bucket(&bucket)
                .key(key)
                .range(format!("bytes={offset}-{end}"))
                .if_match(revision)
                .send()
                .await
                .map_err(|error| {
                    if error
                        .raw_response()
                        .is_some_and(|response| matches!(response.status().as_u16(), 409 | 412))
                    {
                        Failure::other("S3 object changed while it was being viewed")
                    } else {
                        sdk_error(error)
                    }
                })
        })
        .await?;
        if response.e_tag() != Some(revision) {
            return Err(Failure::other("S3 returned a different object revision"));
        }
        let range = response
            .content_range()
            .ok_or_else(|| Failure::other("S3 did not return a byte range"))?;
        let (actual, total) = range
            .strip_prefix("bytes ")
            .and_then(|r| r.split_once('/'))
            .ok_or_else(|| Failure::other("S3 returned an invalid byte range"))?;
        if actual != format!("{offset}-{end}") {
            return Err(Failure::other("S3 returned an unexpected byte range"));
        }
        let size: u64 = total
            .parse()
            .map_err(|_| Failure::other("S3 returned an invalid object size"))?;
        if size <= end {
            return Err(Failure::other("S3 returned an invalid object size"));
        }
        let mut bytes = Vec::with_capacity(length as usize);
        while let Some(chunk) = cancellable(job, async {
            response
                .body
                .next()
                .await
                .transpose()
                .map_err(|e| Failure::other(format!("S3: {e}")))
        })
        .await?
        {
            if chunk.len() > length as usize - bytes.len() {
                return Err(Failure::other("S3 returned too many bytes"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != length as usize {
            return Err(Failure::other("S3 returned too few bytes"));
        }
        (size, revision.to_owned(), bytes)
    };
    send(Response::Data {
        id,
        size,
        revision,
        data: STANDARD.encode(bytes),
    });
    done(id, None, None, None);
    Ok(())
}

#[allow(deprecated)]
async fn commit_write(clients: &Clients, job: &Job, stage: StagedWrite, progress: Option<UploadProgress>) -> Result<(), Failure> {
    const PART_SIZE: u64 = 16 * 1024 * 1024;
    let (_, bucket, prefix) = location(&stage.path)?;
    let key = prefix
        .strip_suffix('/')
        .filter(|key| !key.is_empty())
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "A bucket is not a file"))?;
    let client = bucket_client(
        &cancellable(job, client(clients, &stage.path)).await?,
        job,
        &bucket,
    )
    .await?;
    validate_destination(&client, job, &bucket, key).await?;
    let (metadata, tags) = if let Some(revision) = stage.revision.as_deref() {
        let head = cancellable(job, async {
            client
                .head_object()
                .bucket(&bucket)
                .key(key)
                .if_match(revision)
                .send()
                .await
                .map_err(sdk_error)
        })
        .await?;
        if head.e_tag() != Some(revision) {
            return Err(Failure::other("S3 object changed before the write"));
        }
        if head.expires_string().is_some() && head.expires().is_none() {
            return Err(Failure::other("Cannot preserve the S3 object's expiry"));
        }
        let tags = cancellable(job, async {
            client
                .get_object_tagging()
                .bucket(&bucket)
                .key(key)
                .send()
                .await
                .map_err(sdk_error)
        })
        .await?
        .tag_set()
        .iter()
        .map(|tag| {
            format!(
                "{}={}",
                urlencoding::encode(tag.key()),
                urlencoding::encode(tag.value())
            )
        })
        .collect::<Vec<_>>()
        .join("&");
        (Some(head), (!tags.is_empty()).then_some(tags))
    } else {
        (None, None)
    };

    if stage.size <= PART_SIZE {
        let body = staged_body(&stage.file, 0, stage.size).await?;
        let mut put = client.put_object().bucket(&bucket).key(key).body(body);
        if let Some(head) = &metadata {
            put = put
                .set_metadata(head.metadata().cloned())
                .set_content_type(head.content_type().map(str::to_owned))
                .set_content_encoding(head.content_encoding().map(str::to_owned))
                .set_content_language(head.content_language().map(str::to_owned))
                .set_content_disposition(head.content_disposition().map(str::to_owned))
                .set_cache_control(head.cache_control().map(str::to_owned))
                .set_expires(head.expires().cloned())
                .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
                .set_server_side_encryption(head.server_side_encryption().cloned())
                .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
                .set_object_lock_mode(head.object_lock_mode().cloned())
                .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
                .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned())
                .set_tagging(tags);
        }
        put = match &stage.revision {
            Some(revision) => put.if_match(revision),
            None => put.if_none_match("*"),
        };
        job.check()?;
        return put.send().await.map(|_| ()).map_err(|error| {
            let status = error.raw_response().map(|r| r.status().as_u16());
            let failure = sdk_error(error);
            if matches!(status, Some(409 | 412)) {
                failure
            } else {
                Failure::other(format!(
                    "S3 write outcome is uncertain; check the destination: {}",
                    failure.message
                ))
            }
        });
    }

    let mut create = client.create_multipart_upload().bucket(&bucket).key(key);
    if let Some(head) = &metadata {
        create = create
            .set_metadata(head.metadata().cloned())
            .set_content_type(head.content_type().map(str::to_owned))
            .set_content_encoding(head.content_encoding().map(str::to_owned))
            .set_content_language(head.content_language().map(str::to_owned))
            .set_content_disposition(head.content_disposition().map(str::to_owned))
            .set_cache_control(head.cache_control().map(str::to_owned))
            .set_expires(head.expires().cloned())
            .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
            .set_server_side_encryption(head.server_side_encryption().cloned())
            .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
            .set_object_lock_mode(head.object_lock_mode().cloned())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned())
            .set_tagging(tags);
    }
    job.check()?;
    let upload = create.send().await.map_err(|error| {
        let failure = sdk_error(error);
        Failure::other(format!(
            "Cannot start S3 multipart upload; an upload may require cleanup: {}",
            failure.message
        ))
    })?;
    let upload_id = upload
        .upload_id()
        .ok_or_else(|| Failure::other("S3 omitted the multipart upload ID"))?;
    let mut committing = false;
    let result: Result<(), Failure> = async {
        let part_size = PART_SIZE.max(stage.size.div_ceil(10_000));
        let mut offset = 0;
        let mut parts = Vec::new();
        while offset < stage.size {
            let length = part_size.min(stage.size - offset);
            let body = staged_body(&stage.file, offset, length).await?;
            let number = parts.len() as i32 + 1;
            let part = cancellable(job, async {
                client
                    .upload_part()
                    .bucket(&bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .part_number(number)
                    .body(body)
                    .send()
                    .await
                    .map_err(sdk_error)
            })
            .await?;
            let etag = part
                .e_tag()
                .ok_or_else(|| Failure::other("S3 omitted the multipart upload ETag"))?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .e_tag(etag)
                    .build(),
            );
            offset += length;
            if let Some(progress) = progress.as_ref().and_then(|progress| progress.sent(offset)) {
                send(progress);
            }
        }
        let mut complete = client
            .complete_multipart_upload()
            .bucket(&bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        complete = match &stage.revision {
            Some(revision) => complete.if_match(revision),
            None => complete.if_none_match("*"),
        };
        job.check()?;
        committing = true;
        complete.send().await.map_err(|error| {
            let status = error.raw_response().map(|r| r.status().as_u16());
            let failure = sdk_error(error);
            if matches!(status, Some(409 | 412)) {
                committing = false;
                failure
            } else {
                Failure::other(format!(
                    "S3 write outcome is uncertain; check the destination: {}",
                    failure.message
                ))
            }
        })?;
        Ok(())
    }
    .await;
    if let Err(failure) = result {
        if committing {
            return Err(failure);
        }
        if let Err(error) = client
            .abort_multipart_upload()
            .bucket(&bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
        {
            return Err(Failure::other(format!(
                "{}; cannot abort multipart upload: {}",
                failure.message,
                sdk_error(error).message
            )));
        }
        return Err(failure);
    }
    Ok(())
}

async fn staged_body(
    file: &std::fs::File,
    offset: u64,
    length: u64,
) -> Result<aws_sdk_s3::primitives::ByteStream, Failure> {
    use aws_sdk_s3::primitives::{ByteStream, Length};
    let mut file = file
        .try_clone()
        .map_err(|e| Failure::other(format!("Cannot read staged S3 write: {e}")))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| Failure::other(format!("Cannot seek staged S3 write: {e}")))?;
    ByteStream::read_from()
        .file(tokio::fs::File::from_std(file))
        .offset(offset)
        .length(Length::Exact(length))
        .build()
        .await
        .map_err(|e| Failure::other(format!("Cannot read staged S3 write: {e}")))
}

async fn ensure_folder(
    client: &Client,
    job: &Job,
    bucket: &str,
    prefix: &str,
) -> Result<(), Failure> {
    if prefix.is_empty() {
        cancellable(job, async {
            client
                .head_bucket()
                .bucket(bucket)
                .send()
                .await
                .map_err(sdk_error)
        })
        .await?;
    } else {
        let name = prefix.strip_suffix('/').expect("folder prefix");
        if head(client, job, bucket, name).await?.is_some() {
            return Err(Failure::other(format!(
                "An object blocks the folder {name:?}"
            )));
        }
        if !prefix_exists(client, job, bucket, prefix).await? {
            return Err(Failure::new(code::NOT_FOUND, "S3 folder not found"));
        }
    }
    Ok(())
}

fn key(prefix: &str, name: &str) -> Result<String, Failure> {
    checked_name(name)?;
    let key = format!("{prefix}{name}");
    if key.len() > 1024 {
        return Err(Failure::new(
            code::INVALID_NAME,
            "S3 object keys cannot exceed 1024 UTF-8 bytes",
        ));
    }
    Ok(key)
}

async fn mkdir(client: &Client, job: &Job, id: u64, path: &str, name: &str) -> Result<(), Failure> {
    let (_, bucket, mut prefix) = location(path)?;
    let client = &bucket_client(client, job, &bucket).await?;
    let parts = NameRules::basic("/")
        .components(name, "/")
        .map_err(|message| Failure::new(code::INVALID_NAME, message))?;
    ensure_folder(client, job, &bucket, &prefix).await?;
    let first = parts[0].to_owned();
    for (index, part) in parts.iter().enumerate() {
        let current = key(&prefix, part)?;
        match item_kind(client, job, &bucket, &current).await? {
            Some(Kind::File) => {
                return Err(Failure::new(code::EXISTS, format!("{part:?} is an object")))
            }
            Some(Kind::Dir) if index + 1 == parts.len() => {
                return Err(Failure::new(code::EXISTS, "Folder already exists"));
            }
            _ => {}
        }
        prefix = format!("{current}/");
    }
    if prefix.len() > 1024 {
        return Err(Failure::new(
            code::INVALID_NAME,
            "S3 object keys cannot exceed 1024 UTF-8 bytes",
        ));
    }
    job.check()?;
    client
        .put_object()
        .bucket(bucket)
        .key(prefix)
        .if_none_match("*")
        .send()
        .await
        .map_err(sdk_error)?;
    send(Response::Items {
        id,
        items: vec![directory(first.clone())],
    });
    done(id, None, None, Some(first));
    Ok(())
}

fn progress(
    id: u64,
    completed: u64,
    total: usize,
    bytes: u64,
    skipped: u64,
    current: Option<String>,
) {
    send(Response::Progress {
        id,
        done: completed,
        total: Some(total as u64),
        bytes,
        total_bytes: None,
        current,
        skipped,
        waiting: None,
    });
}

async fn delete_object(
    client: &Client,
    job: &Job,
    bucket: &str,
    object: &Object,
) -> Result<(), Failure> {
    job.check()?;
    client
        .delete_object()
        .bucket(bucket)
        .key(&object.key)
        .if_match(&object.etag)
        .send()
        .await
        .map_err(sdk_error)?;
    Ok(())
}

async fn delete(
    client: &Client,
    job: &Job,
    id: u64,
    path: &str,
    names: &[String],
    trash: bool,
) -> Result<(), Failure> {
    if trash {
        return Err(Failure::new(code::UNSUPPORTED, "S3 has no trash"));
    }
    let (_, bucket, prefix) = location(path)?;
    let client = &bucket_client(client, job, &bucket).await?;
    ensure_folder(client, job, &bucket, &prefix).await?;
    let mut seen = HashSet::new();
    for name in names {
        checked_name(name)?;
        if !seen.insert(name) {
            return Err(Failure::new(
                code::INVALID_NAME,
                format!("Duplicate item {name:?}"),
            ));
        }
    }
    progress(id, 0, names.len(), 0, 0, None);
    let mut bytes = 0u64;
    let mut last_progress = Instant::now();
    for (index, name) in names.iter().enumerate() {
        let key = key(&prefix, name)?;
        let selected = item(client, job, &bucket, &key).await?.ok_or_else(|| {
            Failure::new(code::NOT_FOUND, format!("Item {name:?} no longer exists"))
        })?;
        let (selected_objects, folder) = match selected {
            Item::File(object) => (vec![object], false),
            Item::Folder(objects) => (objects, true),
        };
        for object in &selected_objects {
            if last_progress.elapsed() >= Duration::from_millis(100) {
                progress(id, index as u64, names.len(), bytes, 0, Some(name.clone()));
                last_progress = Instant::now();
            }
            let next_bytes = bytes.checked_add(object.size as u64).ok_or_else(|| {
                Failure::other("S3 operation byte count exceeds the supported range")
            })?;
            delete_object(client, job, &bucket, object).await?;
            bytes = next_bytes;
        }
        if folder && prefix_exists(client, job, &bucket, &format!("{key}/")).await? {
            return Err(Failure::other(format!(
                "Folder {name:?} changed while it was being deleted"
            )));
        }
        send(Response::Item {
            id,
            name: name.clone(),
            to: None,
        });
    }
    progress(id, names.len() as u64, names.len(), bytes, 0, None);
    done(id, None, None, None);
    Ok(())
}

async fn ask_overwrite(
    job: &Job,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
    id: u64,
    q: u64,
    name: &str,
    src: &Object,
    dst: &Object,
) -> Result<(bool, bool), Failure> {
    send(Response::Ask {
        id,
        q,
        kind: ask::EXISTS.into(),
        name: name.into(),
        message: format!("{name:?} already exists. Replace it?"),
        choices: vec![
            Choice::new("overwrite", "Overwrite"),
            Choice::new("skip", "Skip"),
        ],
        all: true,
        src: Some(src.info()),
        dst: Some(dst.info()),
    });
    loop {
        job.check()?;
        tokio::select! {
            _ = job.notify.notified() => job.check()?,
            answer = answers.recv() => match answer {
                Some((answer_q, choice, all)) if answer_q == q && choice == "overwrite" => return Ok((true, all)),
                Some((answer_q, choice, all)) if answer_q == q && choice == "skip" => return Ok((false, all)),
                Some(_) => {},
                None => return Err(Failure::new(code::CANCELLED, "Cancelled")),
            }
        }
    }
}

fn copy_source(bucket: &str, key: &str) -> String {
    format!("/{bucket}/{}", urlencoding::encode(key))
}

async fn transfer_bytes(
    client: &Client,
    job: &Job,
    bucket: &str,
    source: &Object,
    start: i64,
    length: i64,
) -> Result<Vec<u8>, Failure> {
    let mut request = client
        .get_object()
        .bucket(bucket)
        .key(&source.key)
        .if_match(&source.etag);
    if length > 0 {
        request = request.range(format!("bytes={start}-{}", start + length - 1));
    }
    let mut response = cancellable(job, async { request.send().await.map_err(sdk_error) }).await?;
    if response.e_tag() != Some(source.etag.as_str()) || response.content_length() != Some(length) {
        return Err(Failure::other(format!(
            "Source object {:?} changed during the copy",
            source.key
        )));
    }
    if length > 0 {
        let expected = format!("bytes {start}-{}/{}", start + length - 1, source.size);
        if response.content_range() != Some(expected.as_str()) {
            return Err(Failure::other("S3 returned an unexpected source range"));
        }
    }
    let mut bytes = Vec::with_capacity(length as usize);
    while let Some(chunk) = cancellable(job, async {
        response
            .body
            .next()
            .await
            .transpose()
            .map_err(|error| Failure::other(format!("S3: {error}")))
    })
    .await?
    {
        if chunk.len() > length as usize - bytes.len() {
            return Err(Failure::other("S3 returned too many source bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() != length as usize {
        return Err(Failure::other("S3 returned too few source bytes"));
    }
    Ok(bytes)
}

#[allow(deprecated, clippy::too_many_arguments)]
async fn transfer_object(
    src: &Client,
    dst: &Client,
    job: &Job,
    src_bucket: &str,
    source: &Object,
    dst_bucket: &str,
    dst_key: &str,
    target: Option<&Object>,
) -> Result<(), Failure> {
    const PART_SIZE: i64 = 16 * 1024 * 1024;
    const MAX_SIZE: i64 = 5 * 1024 * 1024 * 1024 * 1024;
    if source.size > MAX_SIZE {
        return Err(Failure::other("Object exceeds the maximum S3 object size"));
    }
    let head = cancellable(job, async {
        src.head_object()
            .bucket(src_bucket)
            .key(&source.key)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    if head.e_tag() != Some(source.etag.as_str()) || head.content_length() != Some(source.size) {
        return Err(Failure::other(format!(
            "Source object {:?} changed during the copy",
            source.key
        )));
    }
    if head.expires_string().is_some() && head.expires().is_none() {
        return Err(Failure::other(format!(
            "Cannot preserve the expiry of {:?}",
            source.key
        )));
    }
    let tags = cancellable(job, async {
        src.get_object_tagging()
            .bucket(src_bucket)
            .key(&source.key)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?
    .tag_set()
    .iter()
    .map(|tag| {
        format!(
            "{}={}",
            urlencoding::encode(tag.key()),
            urlencoding::encode(tag.value())
        )
    })
    .collect::<Vec<_>>()
    .join("&");
    if source.size <= PART_SIZE {
        let bytes = transfer_bytes(src, job, src_bucket, source, 0, source.size).await?;
        let mut put = dst
            .put_object()
            .bucket(dst_bucket)
            .key(dst_key)
            .body(aws_sdk_s3::primitives::ByteStream::from(bytes))
            .set_metadata(head.metadata().cloned())
            .set_content_type(head.content_type().map(str::to_owned))
            .set_content_encoding(head.content_encoding().map(str::to_owned))
            .set_content_language(head.content_language().map(str::to_owned))
            .set_content_disposition(head.content_disposition().map(str::to_owned))
            .set_cache_control(head.cache_control().map(str::to_owned))
            .set_expires(head.expires().cloned())
            .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
            .set_server_side_encryption(head.server_side_encryption().cloned())
            .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
            .set_object_lock_mode(head.object_lock_mode().cloned())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned())
            .set_tagging((!tags.is_empty()).then_some(tags));
        put = match target {
            Some(target) => put.if_match(&target.etag),
            None => put.if_none_match("*"),
        };
        cancellable(job, async { put.send().await.map_err(sdk_error) }).await?;
        return Ok(());
    }
    let upload = cancellable(job, async {
        dst.create_multipart_upload()
            .bucket(dst_bucket)
            .key(dst_key)
            .set_metadata(head.metadata().cloned())
            .set_content_type(head.content_type().map(str::to_owned))
            .set_content_encoding(head.content_encoding().map(str::to_owned))
            .set_content_language(head.content_language().map(str::to_owned))
            .set_content_disposition(head.content_disposition().map(str::to_owned))
            .set_cache_control(head.cache_control().map(str::to_owned))
            .set_expires(head.expires().cloned())
            .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
            .set_server_side_encryption(head.server_side_encryption().cloned())
            .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
            .set_object_lock_mode(head.object_lock_mode().cloned())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned())
            .set_tagging((!tags.is_empty()).then_some(tags))
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    let upload_id = upload
        .upload_id()
        .ok_or_else(|| Failure::other("S3 omitted the multipart upload ID"))?;
    let result: Result<(), Failure> = async {
        let part_size = PART_SIZE.max((source.size + 9999) / 10000);
        let mut start = 0;
        let mut parts = Vec::new();
        while start < source.size {
            let length = part_size.min(source.size - start);
            let bytes = transfer_bytes(src, job, src_bucket, source, start, length).await?;
            let number = parts.len() as i32 + 1;
            let part = cancellable(job, async {
                dst.upload_part()
                    .bucket(dst_bucket)
                    .key(dst_key)
                    .upload_id(upload_id)
                    .part_number(number)
                    .body(aws_sdk_s3::primitives::ByteStream::from(bytes))
                    .send()
                    .await
                    .map_err(sdk_error)
            })
            .await?;
            let etag = part
                .e_tag()
                .ok_or_else(|| Failure::other("S3 omitted the multipart upload ETag"))?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .e_tag(etag)
                    .build(),
            );
            start += length;
        }
        let mut complete = dst
            .complete_multipart_upload()
            .bucket(dst_bucket)
            .key(dst_key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        complete = match target {
            Some(target) => complete.if_match(&target.etag),
            None => complete.if_none_match("*"),
        };
        cancellable(job, async { complete.send().await.map_err(sdk_error) }).await?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        if let Err(abort) = dst
            .abort_multipart_upload()
            .bucket(dst_bucket)
            .key(dst_key)
            .upload_id(upload_id)
            .send()
            .await
        {
            return Err(Failure::other(format!(
                "{}; could not abort multipart upload: {}",
                error.message,
                sdk_error(abort).message
            )));
        }
        return Err(error);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn copy_object(
    src_client: &Client,
    dst_client: &Client,
    job: &Job,
    src_bucket: &str,
    source: &Object,
    dst_bucket: &str,
    dst_key: &str,
    target: Option<&Object>,
    cross_profile: bool,
) -> Result<(), Failure> {
    job.check()?;
    if cross_profile {
        return transfer_object(
            src_client, dst_client, job, src_bucket, source, dst_bucket, dst_key, target,
        )
        .await;
    }
    if source.size > 5 * 1024i64 * 1024 * 1024 * 10_000 {
        return Err(Failure::other(
            "Object exceeds the maximum S3 multipart copy size",
        ));
    }
    if source.size > 5 * 1024 * 1024 * 1024 {
        return multipart_copy(
            src_client, dst_client, job, src_bucket, source, dst_bucket, dst_key, target, None,
        )
        .await;
    }
    let head = cancellable(job, async {
        src_client
            .head_object()
            .bucket(src_bucket)
            .key(&source.key)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    if head.e_tag() != Some(source.etag.as_str()) || head.content_length() != Some(source.size) {
        return Err(Failure::other(format!(
            "Source object {:?} changed during the copy",
            source.key
        )));
    }
    let mut request = dst_client
        .copy_object()
        .bucket(dst_bucket)
        .key(dst_key)
        .copy_source(copy_source(src_bucket, &source.key))
        .copy_source_if_match(&source.etag)
        .set_server_side_encryption(head.server_side_encryption().cloned())
        .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
        .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
        .set_object_lock_mode(head.object_lock_mode().cloned())
        .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
        .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned());
    request = if let Some(target) = target {
        request.if_match(&target.etag)
    } else {
        request.if_none_match("*")
    };
    job.check()?;
    request.send().await.map_err(sdk_error)?;
    Ok(())
}

/// New headers for a copy (Properties changing an object over 5 GB, copied
/// onto itself in parts): these replace the source's.
pub(crate) struct Overrides {
    pub metadata: HashMap<String, String>,
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub content_encoding: Option<String>,
    pub content_language: Option<String>,
    pub storage_class: Option<String>,
}

#[allow(deprecated)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn multipart_copy(
    src_client: &Client,
    dst_client: &Client,
    job: &Job,
    src_bucket: &str,
    source: &Object,
    dst_bucket: &str,
    dst_key: &str,
    target: Option<&Object>,
    overrides: Option<&Overrides>,
) -> Result<(), Failure> {
    let head = cancellable(job, async {
        src_client
            .head_object()
            .bucket(src_bucket)
            .key(&source.key)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    if head.e_tag() != Some(source.etag.as_str()) || head.content_length() != Some(source.size) {
        return Err(Failure::other(format!(
            "Source object {:?} changed during the copy",
            source.key
        )));
    }
    if head.expires_string().is_some() && head.expires().is_none() {
        return Err(Failure::other(format!(
            "Cannot preserve the expiry of {:?}",
            source.key
        )));
    }
    let tags = cancellable(job, async {
        src_client
            .get_object_tagging()
            .bucket(src_bucket)
            .key(&source.key)
            .send()
            .await
            .map_err(sdk_error)
    })
    .await?;
    let tags = tags
        .tag_set()
        .iter()
        .map(|tag| {
            format!(
                "{}={}",
                urlencoding::encode(tag.key()),
                urlencoding::encode(tag.value())
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    job.check()?;
    let upload = dst_client.create_multipart_upload().bucket(dst_bucket).key(dst_key);
    let upload = match overrides {
        Some(o) => upload
            .set_metadata(Some(o.metadata.clone()))
            .set_content_type(o.content_type.clone())
            .set_content_encoding(o.content_encoding.clone())
            .set_content_language(o.content_language.clone())
            .set_content_disposition(o.content_disposition.clone())
            .set_cache_control(o.cache_control.clone())
            .set_storage_class(o.storage_class.as_deref().map(aws_sdk_s3::types::StorageClass::from)),
        None => upload
            .set_metadata(head.metadata().cloned())
            .set_content_type(head.content_type().map(str::to_owned))
            .set_content_encoding(head.content_encoding().map(str::to_owned))
            .set_content_language(head.content_language().map(str::to_owned))
            .set_content_disposition(head.content_disposition().map(str::to_owned))
            .set_cache_control(head.cache_control().map(str::to_owned)),
    };
    let upload = upload
        .set_expires(head.expires().cloned())
        .set_website_redirect_location(head.website_redirect_location().map(str::to_owned))
        .set_server_side_encryption(head.server_side_encryption().cloned())
        .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
        .set_object_lock_mode(head.object_lock_mode().cloned())
        .set_object_lock_retain_until_date(head.object_lock_retain_until_date().cloned())
        .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status().cloned())
        .set_tagging((!tags.is_empty()).then_some(tags))
        .send()
        .await
        .map_err(sdk_error)?;
    let upload_id = upload
        .upload_id()
        .ok_or_else(|| Failure::other("S3 omitted the multipart upload ID"))?;
    let result: Result<(), Failure> = async {
        let part_size = (64 * 1024 * 1024i64).max((source.size + 9999) / 10000);
        let mut start = 0;
        let mut parts = Vec::new();
        while start < source.size {
            job.check()?;
            let end = (start + part_size).min(source.size) - 1;
            let number = parts.len() as i32 + 1;
            let part = dst_client
                .upload_part_copy()
                .bucket(dst_bucket)
                .key(dst_key)
                .upload_id(upload_id)
                .part_number(number)
                .copy_source(copy_source(src_bucket, &source.key))
                .copy_source_if_match(&source.etag)
                .copy_source_range(format!("bytes={start}-{end}"))
                .send()
                .await
                .map_err(sdk_error)?;
            let etag = part
                .copy_part_result()
                .and_then(|part| part.e_tag())
                .ok_or_else(|| Failure::other("S3 omitted the multipart copy ETag"))?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .e_tag(etag)
                    .build(),
            );
            start = end + 1;
        }
        job.check()?;
        let mut complete = dst_client
            .complete_multipart_upload()
            .bucket(dst_bucket)
            .key(dst_key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        complete = if let Some(target) = target {
            complete.if_match(&target.etag)
        } else {
            complete.if_none_match("*")
        };
        complete.send().await.map_err(sdk_error)?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        if let Err(abort) = dst_client
            .abort_multipart_upload()
            .bucket(dst_bucket)
            .key(dst_key)
            .upload_id(upload_id)
            .send()
            .await
        {
            return Err(Failure::other(format!(
                "{}; could not abort multipart upload: {}",
                error.message,
                sdk_error(abort).message
            )));
        }
        return Err(error);
    }
    Ok(())
}

async fn rename(
    client: &Client,
    job: &Job,
    id: u64,
    path: &str,
    name: &str,
    to: &str,
) -> Result<(), Failure> {
    let (_, bucket, prefix) = location(path)?;
    let client = &bucket_client(client, job, &bucket).await?;
    let source_key = key(&prefix, name)?;
    let target_key = key(&prefix, to)?;
    ensure_folder(client, job, &bucket, &prefix).await?;
    let selected = item(client, job, &bucket, &source_key)
        .await?
        .ok_or_else(|| Failure::new(code::NOT_FOUND, format!("Item {name:?} no longer exists")))?;
    if source_key != target_key {
        if item_kind(client, job, &bucket, &target_key)
            .await?
            .is_some()
        {
            return Err(Failure::new(
                code::EXISTS,
                format!("Item {to:?} already exists"),
            ));
        }
        let (sources, src_prefix, dst_prefix) = match &selected {
            Item::File(object) => (vec![object.clone()], source_key.clone(), target_key.clone()),
            Item::Folder(objects) => (
                objects.clone(),
                format!("{source_key}/"),
                format!("{target_key}/"),
            ),
        };
        for object in &sources {
            let suffix = object.key.strip_prefix(&src_prefix).expect("source prefix");
            let destination = format!("{dst_prefix}{suffix}");
            if destination.len() > 1024 {
                return Err(Failure::new(
                    code::INVALID_NAME,
                    "S3 object keys cannot exceed 1024 UTF-8 bytes",
                ));
            }
            validate_destination(client, job, &bucket, &destination).await?;
            copy_object(
                client,
                client,
                job,
                &bucket,
                object,
                &bucket,
                &destination,
                None,
                false,
            )
            .await?;
        }
        for object in &sources {
            delete_object(client, job, &bucket, object).await?;
        }
        if matches!(selected, Item::Folder(_))
            && prefix_exists(client, job, &bucket, &format!("{source_key}/")).await?
        {
            return Err(Failure::other(format!(
                "Folder {name:?} changed while it was being renamed"
            )));
        }
    }
    let entry = match selected {
        Item::File(object) => file(to.to_owned(), Some(object.size), None),
        Item::Folder(_) => directory(to.to_owned()),
    };
    send(Response::Items {
        id,
        items: vec![entry],
    });
    done(id, None, None, Some(to.to_owned()));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn transfer(
    clients: &Clients,
    job: &Job,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
    id: u64,
    path: &str,
    names: &[String],
    dst: &str,
    rename_to: Option<&str>,
    moving: bool,
) -> Result<(), Failure> {
    let (path, src_bucket, src_prefix) = location(path)?;
    let dst = paths::normalize(dst, Some(&path))
        .map_err(|message| Failure::new(code::INVALID_PATH, message))?;
    let (_, dst_bucket, dst_prefix) = location(&dst)?;
    let src_profile = paths::profile(&path).expect("validated profile");
    let dst_profile = paths::profile(&dst).expect("validated profile");
    let src_client = &bucket_client(
        &cancellable(job, client(clients, &path)).await?,
        job,
        &src_bucket,
    )
    .await?;
    let dst_client = if src_profile == dst_profile && src_bucket == dst_bucket {
        src_client.clone()
    } else {
        bucket_client(
            &cancellable(job, client(clients, &dst)).await?,
            job,
            &dst_bucket,
        )
        .await?
    };
    ensure_folder(src_client, job, &src_bucket, &src_prefix).await?;
    ensure_folder(&dst_client, job, &dst_bucket, &dst_prefix).await?;
    if rename_to.is_some() && names.len() != 1 {
        return Err(Failure::new(
            code::INVALID_NAME,
            "A new name requires exactly one item",
        ));
    }
    if let Some(name) = rename_to {
        checked_name(name)?;
    }
    let mut seen = HashSet::new();
    for name in names {
        checked_name(name)?;
        if !seen.insert(name) {
            return Err(Failure::new(
                code::INVALID_NAME,
                format!("Duplicate item {name:?}"),
            ));
        }
    }
    let mut q = 0;
    let mut always = None;
    let mut bytes = 0;
    let mut skipped_count = 0;
    progress(id, 0, names.len(), bytes, skipped_count, None);
    for (index, name) in names.iter().enumerate() {
        job.check()?;
        let source_key = key(&src_prefix, name)?;
        let selected = item(src_client, job, &src_bucket, &source_key)
            .await?
            .ok_or_else(|| {
                Failure::new(code::NOT_FOUND, format!("Item {name:?} no longer exists"))
            })?;
        let mut target_name = rename_to.unwrap_or(name).to_owned();
        let mut target_key = key(&dst_prefix, &target_name)?;
        if src_profile != dst_profile && src_bucket == dst_bucket && source_key == target_key {
            return Err(Failure::new(
                code::INVALID_PATH,
                "The source and destination may refer to the same S3 object; choose a different destination",
            ));
        }
        if src_bucket == dst_bucket && source_key == target_key {
            if moving {
                send(Response::Item {
                    id,
                    name: name.clone(),
                    to: None,
                });
                progress(
                    id,
                    index as u64 + 1,
                    names.len(),
                    bytes,
                    skipped_count,
                    None,
                );
                continue;
            }
            let (stem, ext) = name
                .rsplit_once('.')
                .filter(|(stem, _)| !stem.is_empty())
                .map_or((name.as_str(), ""), |(stem, _)| (stem, &name[stem.len()..]));
            for number in 2u64.. {
                target_name = format!("{stem} ({number}){ext}");
                target_key = key(&dst_prefix, &target_name)?;
                if item_kind(&dst_client, job, &dst_bucket, &target_key)
                    .await?
                    .is_none()
                {
                    break;
                }
            }
        }
        if matches!(selected, Item::Folder(_))
            && src_bucket == dst_bucket
            && (dst_prefix.starts_with(&format!("{source_key}/")) || target_key == source_key)
        {
            return Err(Failure::new(
                code::INVALID_PATH,
                "A folder cannot be copied or moved into itself",
            ));
        }
        let target = item_kind(&dst_client, job, &dst_bucket, &target_key).await?;
        let (sources, from, to) = match (&selected, &target) {
            (Item::File(_), Some(Kind::Dir)) | (Item::Folder(_), Some(Kind::File)) => {
                return Err(Failure::new(
                    code::EXISTS,
                    format!("{target_name:?} is a different kind of item"),
                ));
            }
            (Item::File(object), _) => {
                (vec![object.clone()], source_key.clone(), target_key.clone())
            }
            (Item::Folder(objects), _) => (
                objects.clone(),
                format!("{source_key}/"),
                format!("{target_key}/"),
            ),
        };
        let mut skipped = false;
        for object in &sources {
            job.check()?;
            let suffix = object.key.strip_prefix(&from).expect("source prefix");
            let dest_key = format!("{to}{suffix}");
            if dest_key.len() > 1024 {
                return Err(Failure::new(
                    code::INVALID_NAME,
                    "S3 object keys cannot exceed 1024 UTF-8 bytes",
                ));
            }
            validate_destination(&dst_client, job, &dst_bucket, &dest_key).await?;
            let existing = head(&dst_client, job, &dst_bucket, &dest_key).await?;
            if let Some(there) = &existing {
                let overwrite = if let Some(value) = always {
                    value
                } else {
                    q += 1;
                    let (value, all) = ask_overwrite(job, answers, id, q, &dest_key, object, there).await?;
                    if all {
                        always = Some(value);
                    }
                    value
                };
                if !overwrite {
                    skipped = true;
                    continue;
                }
            }
            let next_bytes = bytes.checked_add(object.size as u64).ok_or_else(|| {
                Failure::other("S3 operation byte count exceeds the supported range")
            })?;
            copy_object(
                src_client,
                &dst_client,
                job,
                &src_bucket,
                object,
                &dst_bucket,
                &dest_key,
                existing.as_ref(),
                src_profile != dst_profile,
            )
            .await?;
            bytes = next_bytes;
        }
        if !skipped {
            if moving {
                for object in &sources {
                    delete_object(src_client, job, &src_bucket, object).await?;
                }
                if matches!(selected, Item::Folder(_))
                    && prefix_exists(src_client, job, &src_bucket, &format!("{source_key}/"))
                        .await?
                {
                    return Err(Failure::other(format!(
                        "Folder {name:?} changed while it was being moved"
                    )));
                }
            }
            send(Response::Item {
                id,
                name: name.clone(),
                to: (target_name != *name).then_some(target_name),
            });
        } else {
            skipped_count += 1;
        }
        progress(
            id,
            index as u64 + 1,
            names.len(),
            bytes,
            skipped_count,
            None,
        );
    }
    done(id, Some(dst), None, None);
    Ok(())
}

pub async fn handle(
    request: Request,
    clients: Clients,
    writes: Writes,
    job: Arc<Job>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
) -> Result<(), Failure> {
    let id = request.id();
    match request {
        Request::Unknown { op, .. } => Err(Failure::new(
            code::UNSUPPORTED,
            format!("Unsupported operation {op:?}"),
        )),
        Request::List { path, base, .. } => list(&clients, &job, id, &path, base.as_deref()).await,
        Request::Read {
            path,
            offset,
            length,
            revision,
            ..
        } => {
            read(
                &clients,
                &job,
                id,
                &path,
                offset,
                length,
                revision.as_deref(),
            )
            .await
        }
        Request::WriteCommit { progress, .. } => {
            let stage = take_write(&writes, id)?;
            let progress = progress.then(|| UploadProgress::new(id, stage.size));
            job.check()?;
            commit_write(&clients, &job, stage, progress).await?;
            Ok(())
        }
        Request::WriteBegin { .. } | Request::WriteCompareBegin { .. } | Request::WriteChunk { .. } | Request::WriteAbort { .. } => {
            Err(Failure::other("Unexpected write staging request"))
        }
        Request::RemoveIfRevision { path, revision, .. } => {
            let bytes = revision.as_bytes();
            if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"'
                || !bytes[1..bytes.len() - 1]
                    .iter()
                    .all(|&b| b == 0x21 || (0x23..=0x7e).contains(&b) || b >= 0x80)
            {
                return Err(Failure::other("Invalid S3 object revision"));
            }
            let (_, bucket, prefix) = location(&path)?;
            let key = prefix
                .strip_suffix('/')
                .filter(|key| !key.is_empty())
                .ok_or_else(|| Failure::new(code::INVALID_PATH, "A bucket is not a file"))?;
            let client = bucket_client(
                &cancellable(&job, client(&clients, &path)).await?,
                &job,
                &bucket,
            )
            .await?;
            job.check()?;
            client
                .delete_object()
                .bucket(&bucket)
                .key(key)
                .if_match(revision)
                .send()
                .await
                .map_err(sdk_error)?;
            done(id, None, None, None);
            Ok(())
        }
        Request::RemoveEmptyDir { path, .. } => {
            let (_, bucket, prefix) = location(&path)?;
            if prefix.is_empty() {
                return Err(Failure::new(code::INVALID_PATH, "A bucket is not a folder"));
            }
            let client = bucket_client(
                &cancellable(&job, client(&clients, &path)).await?,
                &job,
                &bucket,
            )
            .await?;
            let found = objects(&client, &job, &bucket, &prefix).await?;
            if found.iter().any(|object| object.key != prefix || object.size != 0) {
                return Err(Failure::other(
                    "Source folder is no longer empty or has a nonempty marker",
                ));
            }
            if let Some(marker) = found.first() {
                delete_object(&client, &job, &bucket, marker).await?;
            }
            if prefix_exists(&client, &job, &bucket, &prefix).await? {
                return Err(Failure::other("Source folder changed while it was being removed"));
            }
            done(id, None, None, None);
            Ok(())
        }
        Request::Roots { .. } => {
            let items = profiles()
                .await?
                .into_iter()
                .map(|name| {
                    Root::new(
                        format!("/{}", paths::profile_component(&name)),
                        name,
                        root::PROFILE,
                    )
                })
                .collect();
            send(Response::Roots {
                id,
                group: "AWS S3".into(),
                path: Some(String::new()),
                items,
                actions: Vec::new(),
            });
            done(id, None, None, None);
            Ok(())
        }
        Request::Mkdir { path, name, .. } => {
            mkdir(
                &cancellable(&job, client(&clients, &path)).await?,
                &job,
                id,
                &path,
                &name,
            )
            .await
        }
        Request::Rename { path, name, to, .. } => {
            rename(
                &cancellable(&job, client(&clients, &path)).await?,
                &job,
                id,
                &path,
                &name,
                &to,
            )
            .await
        }
        Request::Delete {
            path, names, trash, ..
        } => {
            delete(
                &cancellable(&job, client(&clients, &path)).await?,
                &job,
                id,
                &path,
                &names,
                trash,
            )
            .await
        }
        Request::Copy {
            path,
            names,
            dst,
            rename_to,
            move_items,
            ..
        } => {
            transfer(
                &clients,
                &job,
                &mut answers,
                id,
                &path,
                &names,
                &dst,
                rename_to.as_deref(),
                move_items,
            )
            .await
        }
        Request::Details { .. } | Request::Size { .. } | Request::FormAnswer { .. } | Request::UnlockAnswer { .. } | Request::Renames { .. } | Request::Link { .. }
        | Request::ContainerBegin { .. } | Request::ContainerCommit { .. }
        | Request::ContainerRead { .. } | Request::ContainerAbort { .. }
        | Request::ShellOpen { .. } | Request::ShellInput { .. } | Request::ShellResize { .. } | Request::ShellCd { .. }
        | Request::RowsOpen { .. } | Request::RowsFetch { .. } | Request::Cell { .. }
        | Request::SetMtime { .. } | Request::RootAction { .. } | Request::Reorder { .. } | Request::Principals { .. } => Err(Failure::new(
            code::UNSUPPORTED,
            "Operation is not supported",
        )),
        // Run by `props::handle` (see `main`).
        Request::Props { .. } | Request::SetProps { .. } => Err(Failure::other("Unexpected request")),
        Request::Hello { .. } | Request::Cancel { .. } | Request::Answer { .. } => {
            Err(Failure::other("Unexpected request"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(key: &str) -> Object {
        Object {
            key: key.into(),
            etag: "\"etag\"".into(),
            size: 1,
            modified: None,
        }
    }

    #[test]
    fn rejects_unrepresentable_and_ambiguous_folder_contents() {
        assert!(validate_folder(&[obj("dir/a"), obj("dir/a/b")], "dir/").is_err());
        assert!(validate_folder(&[obj("dir/a//b")], "dir/").is_err());
        assert!(validate_folder(&[obj("dir/a//")], "dir/").is_err());
        assert!(validate_folder(&[obj("dir/../b")], "dir/").is_err());
        assert!(validate_folder(&[obj("dir/a/"), obj("dir/a/b")], "dir/").is_ok());
    }

    #[test]
    fn encodes_copy_source_without_losing_key_characters() {
        assert_eq!(
            copy_source("bucket", "dir/a+b #.txt"),
            "/bucket/dir%2Fa%2Bb%20%23.txt"
        );
    }
}
