//! `props` and `set_props` for S3 objects: storage class, the content
//! headers, user metadata and tags; ETag, version and encryption shown.
//!
//! Tags are changed in place (`PutObjectTagging`). Everything else can only
//! be changed by copying the object onto itself with new headers, guarded
//! by its ETag so a concurrent upload is never overwritten; those
//! properties say so in their `confirm`, so xcmd asks first. "Folders" are
//! prefixes: changing one changes every object under it (with `recurse`).

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use aws_sdk_s3::types::{MetadataDirective, StorageClass, Tag, Tagging, TaggingDirective};
use aws_sdk_s3::Client;
use tokio::sync::mpsc;
use xcmd_protocol::{ask, code, Choice, Kind, PropChange, PropDecl, PropItem, PropType, PropValue, Response};

use super::{bucket_client, cancellable, client, done, item, key, location, progress, sdk_error, Clients, Failure, Item, Object};
use crate::{send, Answer, Job};

const GROUP: &str = "s3";

/// Changing these copies the object onto itself.
const COPY: &str = "Each object is copied onto itself (one request per object): its Last modified changes, and a versioned bucket keeps (and bills for) the old version.";

/// The header properties: (key, label).
const HEADERS: &[(&str, &str)] = &[
    ("content_type", "Content type"),
    ("cache_control", "Cache control"),
    ("content_disposition", "Content disposition"),
    ("content_encoding", "Content encoding"),
    ("content_language", "Content language"),
];

pub fn decls() -> Vec<PropDecl> {
    let file = |d: PropDecl| d.only(Kind::File);
    let mut d = vec![
        file(PropDecl::new("etag", "ETag", PropType::Text, GROUP)),
        file(PropDecl::new("version", "Version", PropType::Text, GROUP)),
        file(PropDecl::new("encryption", "Encryption", PropType::Text, GROUP)),
        file(
            PropDecl::new("storage_class", "Storage class", PropType::Choice, GROUP)
                .recurse()
                .choices(&[
                    ("STANDARD", "Standard"),
                    ("INTELLIGENT_TIERING", "Intelligent-Tiering"),
                    ("STANDARD_IA", "Standard-IA"),
                    ("ONEZONE_IA", "One Zone-IA"),
                    ("GLACIER_IR", "Glacier Instant Retrieval"),
                    ("GLACIER", "Glacier Flexible Retrieval"),
                    ("DEEP_ARCHIVE", "Glacier Deep Archive"),
                    ("REDUCED_REDUNDANCY", "Reduced redundancy"),
                ])
                .hint("Objects in Glacier Flexible Retrieval or Deep Archive must be restored before they can be read or changed again.")
                .confirm(COPY),
        ),
    ];
    for (k, label) in HEADERS {
        d.push(file(PropDecl::new(k, label, PropType::Text, GROUP).recurse().confirm(COPY)));
    }
    d.push(file(PropDecl::new("metadata", "Metadata", PropType::Map, GROUP).recurse().confirm(COPY)));
    d.push(file(PropDecl::new("tags", "Tags", PropType::Map, GROUP).recurse()));
    d
}

fn text(v: Option<&str>) -> PropValue {
    v.map_or(PropValue::Null, |s| PropValue::Text(s.to_owned()))
}

/// The values of one object, from its HEAD (and its tags, when `tags`).
async fn values(client: &Client, job: &Job, bucket: &str, key: &str, tags: bool) -> Result<Option<Vec<(String, PropValue)>>, Failure> {
    let head = cancellable(job, async { Ok(client.head_object().bucket(bucket).key(key).send().await) }).await?;
    let head = match head {
        Ok(h) => h,
        Err(e) if e.raw_response().is_some_and(|r| r.status().as_u16() == 404) => return Ok(None),
        Err(e) => return Err(sdk_error(e)),
    };
    let mut v = vec![
        ("etag".to_owned(), text(head.e_tag())),
        ("version".to_owned(), text(head.version_id())),
        ("encryption".to_owned(), text(head.server_side_encryption().map(|s| s.as_str()))),
        // S3 leaves the class out for Standard.
        ("storage_class".to_owned(), PropValue::Text(head.storage_class().map_or("STANDARD", |s| s.as_str()).to_owned())),
        ("content_type".to_owned(), text(head.content_type())),
        ("cache_control".to_owned(), text(head.cache_control())),
        ("content_disposition".to_owned(), text(head.content_disposition())),
        ("content_encoding".to_owned(), text(head.content_encoding())),
        ("content_language".to_owned(), text(head.content_language())),
        (
            "metadata".to_owned(),
            PropValue::Map(head.metadata().map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()),
        ),
    ];
    if tags {
        v.push(("tags".to_owned(), PropValue::Map(get_tags(client, job, bucket, key).await?)));
    }
    Ok(Some(v))
}

async fn get_tags(client: &Client, job: &Job, bucket: &str, key: &str) -> Result<BTreeMap<String, String>, Failure> {
    let out = cancellable(job, async { client.get_object_tagging().bucket(bucket).key(key).send().await.map_err(sdk_error) }).await?;
    Ok(out.tag_set().iter().map(|t| (t.key().to_owned(), t.value().to_owned())).collect())
}

/// Answers `props`: the headers of every object first, then its tags (a
/// request each).
pub async fn props(clients: &Clients, job: &Job, id: u64, path: &str, names: &[String]) -> Result<(), Failure> {
    let (_, bucket, prefix) = location(path)?;
    let client = &bucket_client(&cancellable(job, client(clients, path)).await?, job, &bucket).await?;
    for with_tags in [false, true] {
        let mut items = Vec::new();
        for name in names {
            job.check()?;
            let k = key(&prefix, name)?;
            if let Some(values) = values(client, job, &bucket, &k, with_tags).await? {
                items.push(PropItem { name: name.clone(), values: if with_tags { values.into_iter().filter(|(k, _)| k == "tags").collect() } else { values } });
            }
            if items.len() >= 32 {
                send(Response::Props { id, items: std::mem::take(&mut items) });
            }
        }
        if !items.is_empty() {
            send(Response::Props { id, items });
        }
    }
    done(id, None, None, None);
    Ok(())
}

/// The checked changes of a `set_props`.
struct Changes {
    storage: Option<String>,
    headers: Vec<(&'static str, Option<String>)>,
    metadata: Option<(BTreeMap<String, String>, Vec<String>)>,
    tags: Option<(BTreeMap<String, String>, Vec<String>)>,
}

impl Changes {
    fn copies(&self) -> bool {
        self.storage.is_some() || !self.headers.is_empty() || self.metadata.is_some()
    }
}

fn check(set: &[(String, PropChange)]) -> Result<Changes, Failure> {
    let invalid = |m: String| Failure::new(code::INVALID_VALUE, m);
    let mut c = Changes { storage: None, headers: Vec::new(), metadata: None, tags: None };
    let classes: Vec<String> = decls().into_iter().find(|d| d.key == "storage_class").map(|d| d.choices.into_iter().map(|c| c.key).collect()).unwrap_or_default();
    for (k, change) in set {
        match (k.as_str(), change) {
            ("storage_class", PropChange::Set(PropValue::Text(s))) if classes.contains(s) => c.storage = Some(s.clone()),
            ("metadata", PropChange::Map { put, remove }) => c.metadata = Some((put.clone(), remove.clone())),
            ("tags", PropChange::Map { put, remove }) => {
                if put.len() > 10 {
                    return Err(invalid("S3 allows at most 10 tags per object".into()));
                }
                c.tags = Some((put.clone(), remove.clone()));
            }
            (k, PropChange::Set(v)) if HEADERS.iter().any(|(h, _)| *h == k) => {
                let key = HEADERS.iter().find(|(h, _)| *h == k).map(|(h, _)| *h).unwrap_or_default();
                let value = match v {
                    PropValue::Text(t) if t.trim().is_empty() => None,
                    PropValue::Text(t) => Some(t.trim().to_owned()),
                    PropValue::Null => None,
                    _ => return Err(invalid(format!("Invalid value for “{k}”"))),
                };
                c.headers.push((key, value));
            }
            _ => return Err(invalid(format!("“{k}” can't be changed like that on S3"))),
        }
    }
    Ok(c)
}

fn apply_map(old: &BTreeMap<String, String>, (put, remove): &(BTreeMap<String, String>, Vec<String>)) -> BTreeMap<String, String> {
    let mut m = old.clone();
    for k in remove {
        m.remove(k);
    }
    m.extend(put.iter().map(|(k, v)| (k.clone(), v.clone())));
    m
}

/// Changes one object.
async fn change(client: &Client, job: &Job, bucket: &str, object: &Object, c: &Changes) -> Result<(), Failure> {
    if let Some(tags) = &c.tags {
        let old = get_tags(client, job, bucket, &object.key).await?;
        let new = apply_map(&old, tags);
        if new != old {
            if new.len() > 10 {
                return Err(Failure::other("S3 allows at most 10 tags per object"));
            }
            let set = new
                .iter()
                .map(|(k, v)| Tag::builder().key(k).value(v).build().map_err(|e| Failure::other(e.to_string())))
                .collect::<Result<Vec<_>, _>>()?;
            let tagging = Tagging::builder().set_tag_set(Some(set)).build().map_err(|e| Failure::other(e.to_string()))?;
            job.check()?;
            cancellable(job, async {
                client.put_object_tagging().bucket(bucket).key(&object.key).tagging(tagging).send().await.map_err(sdk_error)
            })
            .await?;
        }
    }
    if !c.copies() {
        return Ok(());
    }
    let head = cancellable(job, async { client.head_object().bucket(bucket).key(&object.key).send().await.map_err(sdk_error) }).await?;
    let etag = head.e_tag().unwrap_or(&object.etag).to_owned();
    let header = |k: &str, old: Option<&str>| -> Option<String> {
        match c.headers.iter().find(|(h, _)| *h == k) {
            Some((_, v)) => v.clone(),
            None => old.map(str::to_owned),
        }
    };
    let old_meta: BTreeMap<String, String> = head.metadata().map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    let meta = match &c.metadata {
        Some(m) => apply_map(&old_meta, m),
        None => old_meta,
    };
    let storage = c.storage.clone().or_else(|| head.storage_class().map(|s| s.as_str().to_owned()));
    if object.size > 5 * 1024 * 1024 * 1024 {
        // Too big to copy at once: in parts, onto itself, guarded the same way.
        let current = Object { etag: etag.clone(), ..object.clone() };
        let overrides = super::Overrides {
            metadata: meta.into_iter().collect(),
            content_type: header("content_type", head.content_type()),
            cache_control: header("cache_control", head.cache_control()),
            content_disposition: header("content_disposition", head.content_disposition()),
            content_encoding: header("content_encoding", head.content_encoding()),
            content_language: header("content_language", head.content_language()),
            storage_class: storage,
        };
        job.check()?;
        return super::multipart_copy(client, client, job, bucket, &current, bucket, &object.key, Some(&current), Some(&overrides)).await;
    }
    let request = client
        .copy_object()
        .bucket(bucket)
        .key(&object.key)
        .copy_source(super::copy_source(bucket, &object.key))
        // Only if it is still the object that was looked at, on both ends.
        .copy_source_if_match(&etag)
        .if_match(&etag)
        .metadata_directive(MetadataDirective::Replace)
        .tagging_directive(TaggingDirective::Copy)
        .set_metadata(Some(meta.into_iter().collect::<HashMap<_, _>>()))
        .set_content_type(header("content_type", head.content_type()))
        .set_cache_control(header("cache_control", head.cache_control()))
        .set_content_disposition(header("content_disposition", head.content_disposition()))
        .set_content_encoding(header("content_encoding", head.content_encoding()))
        .set_content_language(header("content_language", head.content_language()))
        .set_storage_class(storage.map(|s| StorageClass::from(s.as_str())))
        .set_server_side_encryption(head.server_side_encryption().cloned())
        .set_ssekms_key_id(head.ssekms_key_id().map(str::to_owned))
        .set_website_redirect_location(head.website_redirect_location().map(str::to_owned));
    job.check()?;
    cancellable(job, async { request.send().await.map_err(sdk_error) }).await?;
    Ok(())
}

/// Runs a `props` or `set_props` request. Kept apart from
/// [`super::handle`]: their futures there made every request's future big
/// enough to overflow a worker's stack in debug builds.
pub async fn handle(request: xcmd_protocol::Request, clients: Clients, job: std::sync::Arc<Job>, mut answers: mpsc::UnboundedReceiver<Answer>) -> Result<(), Failure> {
    match request {
        xcmd_protocol::Request::Props { id, path, names } => props(&clients, &job, id, &path, &names).await,
        xcmd_protocol::Request::SetProps { id, path, names, set, recurse } => {
            set_props(&clients, &job, &mut answers, id, &path, &names, &set, recurse).await
        }
        _ => Err(Failure::other("Unexpected request")),
    }
}

/// Asks what to do about a failed object: true to try again.
async fn ask_error(job: &Job, answers: &mut mpsc::UnboundedReceiver<Answer>, id: u64, q: u64, name: &str, e: &Failure, always: &mut Option<String>) -> Result<bool, Failure> {
    if let Some(choice) = always {
        return Ok(choice == "retry");
    }
    send(Response::Ask {
        id,
        q,
        kind: ask::ERROR.into(),
        name: name.into(),
        message: format!("Could not change “{name}”: {}", e.message),
        choices: vec![Choice::new("retry", "Try again"), Choice::new("skip", "Skip")],
        all: true,
        src: None,
        dst: None,
    });
    loop {
        job.check()?;
        tokio::select! {
            _ = job.notify.notified() => job.check()?,
            answer = answers.recv() => match answer {
                Some((aq, choice, all)) if aq == q => {
                    if all {
                        *always = Some(choice.clone());
                    }
                    return Ok(choice == "retry");
                }
                Some(_) => {}
                None => return Err(Failure::new(code::CANCELLED, "Cancelled")),
            }
        }
    }
}

/// Runs `set_props`: each named object, or every object under a named
/// folder (with `recurse`), one after another.
#[allow(clippy::too_many_arguments)]
pub async fn set_props(
    clients: &Clients,
    job: &Job,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
    id: u64,
    path: &str,
    names: &[String],
    set: &[(String, PropChange)],
    recurse: bool,
) -> Result<(), Failure> {
    let changes = check(set)?;
    let (_, bucket, prefix) = location(path)?;
    let client = &bucket_client(&cancellable(job, client(clients, path)).await?, job, &bucket).await?;
    let (mut done_n, mut skipped, mut q) = (0u64, 0u64, 0u64);
    let mut always = None;
    let mut last = Instant::now();
    for name in names {
        let k = key(&prefix, name)?;
        let objects = match item(client, job, &bucket, &k).await? {
            Some(Item::File(o)) => vec![o],
            Some(Item::Folder(objects)) if recurse => objects.into_iter().filter(|o| !o.key.ends_with('/')).collect(),
            Some(Item::Folder(_)) => Vec::new(),
            None => return Err(Failure::new(code::NOT_FOUND, format!("Item {name:?} no longer exists"))),
        };
        let mut all_done = true;
        for object in &objects {
            let rel = object.key.strip_prefix(&prefix).unwrap_or(&object.key).to_owned();
            loop {
                match change(client, job, &bucket, object, &changes).await {
                    Ok(()) => {
                        done_n += 1;
                        break;
                    }
                    Err(e) if e.code == Some(code::CANCELLED) => return Err(e),
                    Err(e) => {
                        q += 1;
                        if !ask_error(job, answers, id, q, &rel, &e, &mut always).await? {
                            skipped += 1;
                            all_done = false;
                            break;
                        }
                    }
                }
            }
            if last.elapsed() >= Duration::from_millis(100) {
                send(Response::Progress { id, done: done_n, total: None, bytes: 0, total_bytes: None, current: Some(rel), skipped, waiting: None });
                last = Instant::now();
            }
        }
        if all_done {
            if let Some(values) = values(client, job, &bucket, &k, true).await? {
                send(Response::Props { id, items: vec![PropItem { name: name.clone(), values }] });
            }
            send(Response::Item { id, name: name.clone(), to: None });
        }
    }
    progress(id, done_n, done_n as usize, 0, skipped, None);
    done(id, None, None, None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_changes() {
        let set = vec![
            ("storage_class".to_owned(), PropChange::Set(PropValue::Text("STANDARD_IA".into()))),
            ("content_type".to_owned(), PropChange::Set(PropValue::Text("".into()))),
            ("tags".to_owned(), PropChange::Map { put: [("env".to_owned(), "prod".to_owned())].into(), remove: vec!["old".into()] }),
        ];
        let Ok(c) = check(&set) else { panic!("valid changes") };
        assert!(c.copies());
        assert_eq!(c.storage.as_deref(), Some("STANDARD_IA"));
        assert_eq!(c.headers, vec![("content_type", None)]);
        assert!(check(&[("storage_class".to_owned(), PropChange::Set(PropValue::Text("NOPE".into())))]).is_err());
        assert!(check(&[("etag".to_owned(), PropChange::Set(PropValue::Text("x".into())))]).is_err());
        let Ok(only_tags) = check(&[set[2].clone()]) else { panic!("valid tags") };
        assert!(!only_tags.copies(), "tags alone change in place");
        let old: BTreeMap<String, String> = [("old".to_owned(), "1".to_owned()), ("keep".to_owned(), "2".to_owned())].into();
        let new = apply_map(&old, only_tags.tags.as_ref().unwrap());
        assert_eq!(new, [("env".to_owned(), "prod".to_owned()), ("keep".to_owned(), "2".to_owned())].into());
        // Every declaration that copies says so; tags don't.
        for d in decls() {
            if d.edit {
                assert_eq!(d.confirm.is_some(), d.key != "tags", "{}", d.key);
            }
        }
    }
}
