mod agent;
mod auth;
mod connections;
mod sftp;

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};
use xcmd_protocol::{code, Choice, FormField, Request, Response, UploadProgress};

type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn response(self, id: u64) -> Response {
        Response::error(id, self.code, self.message)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::new("io", error.to_string())
    }
}

struct Answer {
    q: u64,
    choice: String,
    values: BTreeMap<String, String>,
}

impl Drop for Answer {
    fn drop(&mut self) {
        for value in self.values.values_mut() {
            zeroize::Zeroize::zeroize(value);
        }
    }
}

struct Job {
    id: u64,
    cancelled: watch::Receiver<bool>,
    answers: mpsc::UnboundedReceiver<Answer>,
    q: u64,
    commands: Option<mpsc::Receiver<Request>>,
    /// Of a write xcmd wants to hear about.
    upload: Option<UploadProgress>,
}

struct Running {
    cancelled: watch::Sender<bool>,
    answers: mpsc::UnboundedSender<Answer>,
    commands: Option<mpsc::Sender<Request>>,
}

impl Job {
    /// The key of the passwords saved in files (portable xcmd): asks xcmd,
    /// which asks the user for the master password if it must. `None`: not
    /// given (cancelled, or passwords aren't saved here).
    async fn unlock(&mut self) -> Result<Option<xcmd_core::secrets::Key>> {
        self.check()?;
        self.q += 1;
        send(Response::Unlock { id: self.id, q: self.q });
        loop {
            tokio::select! {
                _ = self.cancelled.changed() => {
                    return Err(Failure::new(code::CANCELLED, "Cancelled"));
                }
                answer = self.answers.recv() => {
                    let answer = answer.ok_or_else(|| Failure::new(code::CANCELLED, "Cancelled"))?;
                    if answer.q == self.q {
                        return Ok(answer.values.get("key").and_then(|k| xcmd_core::secrets::decode_key(k)));
                    }
                }
            }
        }
    }

    fn check(&self) -> Result<()> {
        if *self.cancelled.borrow() {
            Err(Failure::new(code::CANCELLED, "Cancelled"))
        } else {
            Ok(())
        }
    }

    async fn form(
        &mut self,
        title: &str,
        message: String,
        fields: Vec<FormField>,
        choices: Vec<Choice>,
    ) -> Result<Answer> {
        self.check()?;
        self.q += 1;
        send(Response::Form {
            id: self.id,
            q: self.q,
            title: title.into(),
            message,
            fields,
            choices,
        });
        loop {
            tokio::select! {
                _ = self.cancelled.changed() => {
                    return Err(Failure::new(code::CANCELLED, "Cancelled"));
                }
                answer = self.answers.recv() => {
                    let answer = answer.ok_or_else(|| Failure::new(code::CANCELLED, "Cancelled"))?;
                    if answer.q == self.q {
                        return Ok(answer);
                    }
                }
            }
        }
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

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let clients = Arc::new(sftp::Clients::default());
    let writes = Arc::new(Mutex::new(HashMap::new()));
    let mut jobs: HashMap<u64, Running> = HashMap::new();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    for line in io::stdin().lock().lines() {
        let line = zeroize::Zeroizing::new(line?);
        if line.trim().is_empty() {
            continue;
        }
        while let Ok(id) = finished_rx.try_recv() {
            jobs.remove(&id);
        }
        let request = match Request::from_line(&line) {
            Ok(request) => request,
            Err(_) => {
                eprintln!("xcmd-plugin-sftp: malformed protocol request");
                continue;
            }
        };
        match request {
            request @ (Request::ShellInput { .. }
            | Request::ShellResize { .. }
            | Request::ShellCd { .. }) => {
                let id = request.id();
                if let Some(running) = jobs.get(&id) {
                    if let Some(commands) = &running.commands {
                        if commands.blocking_send(request).is_err() {
                            let _ = running.cancelled.send(true);
                            send(Response::error(id, "shell", "Shell control channel closed"));
                        }
                    } else {
                        let _ = running.cancelled.send(true);
                        send(Response::error(
                            id,
                            code::UNSUPPORTED,
                            "Request is not a shell session",
                        ));
                    }
                } else {
                    send(Response::error(
                        id,
                        code::NOT_FOUND,
                        "Shell session not found",
                    ));
                }
            }
            Request::Hello { id, protocol } => {
                if protocol != xcmd_protocol::PROTOCOL_VERSION {
                    send(Response::error(
                        id,
                        code::UNSUPPORTED,
                        "Unsupported protocol version",
                    ));
                } else {
                    send(Response::Hello {
                        id,
                        info: Box::new(sftp::info()),
                    });
                }
            }
            Request::Cancel { target, .. } => {
                if let Some(running) = jobs.get(&target) {
                    let _ = running.cancelled.send(true);
                } else if writes.lock().unwrap().remove(&target).is_some() {
                    send(Response::error(target, code::CANCELLED, "Cancelled"));
                }
            }
            Request::FormAnswer {
                target,
                q,
                choice,
                values,
                ..
            } => {
                if let Some(running) = jobs.get(&target) {
                    if running.answers.send(Answer { q, choice, values }).is_err() {
                        eprintln!("xcmd-plugin-sftp: request {target} no longer accepts answers");
                    }
                }
            }
            Request::UnlockAnswer { target, q, key, .. } => {
                if let Some(running) = jobs.get(&target) {
                    let values = key.into_iter().map(|k| ("key".to_owned(), k)).collect();
                    let _ = running.answers.send(Answer { q, choice: "unlock".into(), values });
                }
            }
            Request::WriteBegin {
                id,
                path,
                size,
                revision,
                mtime,
            } => {
                let result = sftp::stage_write(&writes, id, path, size, revision, mtime);
                match result {
                    Ok(()) => send(Response::WriteReady { id, offset: 0 }),
                    Err(error) => send(error.response(id)),
                }
            }
            Request::WriteChunk { id, offset, data } => {
                match sftp::stage_chunk(&writes, id, offset, &data) {
                    Ok(offset) => send(Response::WriteReady { id, offset }),
                    Err(error) => send(error.response(id)),
                }
            }
            Request::WriteAbort { id } => {
                if writes.lock().unwrap().remove(&id).is_some() {
                    send(Response::Done {
                        id,
                        path: None,
                        parent: None,
                        name: None,
                    });
                } else {
                    send(Response::error(
                        id,
                        code::NOT_FOUND,
                        "Write transaction not found",
                    ));
                }
            }
            request => {
                let id = request.id();
                if jobs.contains_key(&id) {
                    send(Response::error(
                        id,
                        code::INVALID_PATH,
                        "Request ID is already in use",
                    ));
                    continue;
                }
                let (cancelled, cancellation) = watch::channel(false);
                let (answers, receiver) = mpsc::unbounded_channel();
                let (commands, command_receiver) = mpsc::channel(64);
                let is_shell = matches!(request, Request::ShellOpen { .. });
                jobs.insert(
                    id,
                    Running {
                        cancelled,
                        answers,
                        commands: is_shell.then_some(commands),
                    },
                );
                let clients = clients.clone();
                let writes = writes.clone();
                let finished = finished_tx.clone();
                runtime.spawn(async move {
                    let mut job = Job {
                        id,
                        cancelled: cancellation,
                        answers: receiver,
                        q: 0,
                        commands: is_shell.then_some(command_receiver),
                        upload: None,
                    };
                    // Dropping an in-flight mutation can hide its result. Network operations
                    // finish first; cancellation is checked between operations instead.
                    if let Err(error) = sftp::handle(request, &clients, &writes, &mut job).await {
                        send(error.response(id));
                    }
                    let _ = finished.send(id);
                });
            }
        }
    }
    for running in jobs.values() {
        let _ = running.cancelled.send(true);
    }
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    Ok(())
}
