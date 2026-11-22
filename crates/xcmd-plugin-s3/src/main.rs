mod paths;
mod s3;

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, Notify, OnceCell};
use xcmd_protocol::{
    code, op, ColumnDef, ColumnType, NameRules, PluginInfo, Request, Response, PROTOCOL_VERSION,
};

type Jobs = Arc<Mutex<HashMap<u64, Arc<Job>>>>;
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
        name: "Amazon S3".into(),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: "/".into(),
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
        ]
        .map(String::from)
        .to_vec(),
        names: NameRules::basic("/"),
        local: false,
    }
}

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let client = Arc::new(OnceCell::new());
    let jobs: Jobs = Arc::default();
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
            request => {
                let id = request.id();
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
                runtime.spawn(async move {
                    let result = s3::handle(request, client, job, receiver).await;
                    if let Err(error) = result {
                        send(error.response(id));
                    }
                    jobs.lock().unwrap().remove(&id);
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
