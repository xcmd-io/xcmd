mod paths;
mod s3;

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, Notify};
use xcmd_protocol::{
    code, op, ColumnDef, ColumnType, NameRules, PluginInfo, Request, Response, PROTOCOL_VERSION,
};

type Jobs = Arc<Mutex<HashMap<u64, Arc<Job>>>>;
type Writes = Arc<Mutex<HashMap<u64, s3::StagedWrite>>>;
type Answer = (u64, String, bool);

struct Job {
    cancelled: AtomicBool,
    notify: Notify,
    answers: mpsc::UnboundedSender<Answer>,
}

impl Job {
    fn check(&self) -> Result<(), s3::Failure> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(s3::Failure::new(code::CANCELLED, "Cancelled"))
        } else {
            Ok(())
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

fn send(response: Response) {
    let mut line = response.to_line();
    line.push('\n');
    let mut stdout = io::stdout().lock();
    if stdout
        .write_all(line.as_bytes())
        .and_then(|_| stdout.flush())
        .is_err()
    {
        std::process::exit(0);
    }
}

fn info() -> PluginInfo {
    PluginInfo {
        props: s3::props::decls(),
        // The AWS profiles: where each one's buckets are.
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef { width: Some(110.0), ..ColumnDef::new("region", "Region", ColumnType::Text) },
            ColumnDef { width: Some(220.0), ..ColumnDef::new("endpoint", "Endpoint", ColumnType::Text) },
        ],
        name: "Amazon S3".into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: String::new(),
        root_name: Some("AWS S3".into()),
        root_icon: Some(xcmd_protocol::root_icon::BUCKET.into()),
        columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef {
                width: Some(56.0),
                ..ColumnDef::new("ext", "Ext", ColumnType::Ext)
            },
            ColumnDef {
                width: Some(72.0),
                ..ColumnDef::new("size", "Size", ColumnType::Size)
            },
            ColumnDef {
                width: Some(118.0),
                ..ColumnDef::new("modified", "Modified", ColumnType::DateTime)
            },
        ],
        ops: [
            op::MKDIR,
            op::RENAME,
            op::DELETE,
            op::COPY,
            op::MOVE,
            op::ROOTS,
            op::READ,
            op::WRITE,
            op::REMOVE_IF_REVISION,
            op::PROPS,
            op::SET_PROPS,
        ]
        .map(String::from)
        .to_vec(),
        names: NameRules::basic("/"),
        local: false,
        container: None,
        package: Some("s3".into()),
        contribution: Some("files".into()),
        roles: vec!["filesystem".into()],
        actions: Vec::new(),
    }
}

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // The SDK's futures are deep: in debug builds a multipart copy
        // came close to the default 2 MiB.
        .thread_stack_size(8 * 1024 * 1024)
        .build()?;
    let client = s3::Clients::default();
    let jobs: Jobs = Arc::default();
    let writes: Writes = Arc::default();
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request = match Request::from_line(&line) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("xcmd-plugin-s3: invalid request: {error}");
                continue;
            }
        };
        match request {
            Request::Hello { id, .. } => send(Response::Hello {
                id,
                info: Box::new(info()),
            }),
            Request::Cancel { target, .. } => {
                if let Some(job) = jobs.lock().unwrap().get(&target) {
                    job.cancel();
                } else if writes.lock().unwrap().remove(&target).is_some() {
                    send(Response::error(target, code::CANCELLED, "Cancelled"));
                }
            }
            Request::Answer {
                target,
                q,
                choice,
                all,
                ..
            } => {
                if let Some(job) = jobs.lock().unwrap().get(&target) {
                    if job.answers.send((q, choice, all)).is_err() {
                        eprintln!("xcmd-plugin-s3: request {target} no longer accepts answers");
                    }
                }
            }
            Request::WriteBegin {
                id,
                path,
                size,
                revision,
                ..
            } => match s3::stage_write(&writes, id, path, size, revision) {
                Ok(()) => send(Response::WriteReady { id, offset: 0 }),
                Err(error) => send(error.response(id)),
            },
            Request::WriteChunk {
                id,
                offset,
                data,
            } => match s3::stage_chunk(&writes, id, offset, &data) {
                Ok(offset) => send(Response::WriteReady { id, offset }),
                Err(error) => send(error.response(id)),
            },
            Request::WriteAbort { id } => match s3::abort_write(&writes, id) {
                Ok(()) => send(Response::Done {
                    id,
                    path: None,
                    parent: None,
                    name: None,
                }),
                Err(error) => send(error.response(id)),
            },
            request => {
                let id = request.id();
                let committing = matches!(request, Request::WriteCommit { .. });
                let (answers, receiver) = mpsc::unbounded_channel();
                let job = Arc::new(Job {
                    cancelled: AtomicBool::new(false),
                    notify: Notify::new(),
                    answers,
                });
                {
                    let mut running = jobs.lock().unwrap();
                    if running.contains_key(&id) {
                        send(Response::error(
                            id,
                            code::INVALID_PATH,
                            "Request ID is already in use",
                        ));
                        continue;
                    }
                    running.insert(id, job.clone());
                }
                let jobs = jobs.clone();
                let client = client.clone();
                let writes = writes.clone();
                if matches!(request, Request::Props { .. } | Request::SetProps { .. }) {
                    runtime.spawn(async move {
                        let result = s3::props::handle(request, client, job, receiver).await;
                        jobs.lock().unwrap().remove(&id);
                        if let Err(error) = result {
                            send(error.response(id));
                        }
                    });
                    continue;
                }
                runtime.spawn(async move {
                    let result = s3::handle(request, client, writes, job, receiver).await;
                    jobs.lock().unwrap().remove(&id);
                    match result {
                        Err(error) => send(error.response(id)),
                        Ok(()) if committing => send(Response::Done { id, path: None, parent: None, name: None }),
                        Ok(()) => {}
                    }
                });
            }
        }
    }
    for job in jobs.lock().unwrap().values() {
        job.cancel();
    }
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    Ok(())
}
