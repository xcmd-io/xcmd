mod agent;
mod auth;
mod connections;
mod sftp;

use std::io;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xcmd_plugin_kit::{send, Plugin};
use xcmd_protocol::{code, Choice, FormField, PluginInfo, Request, Response};

type Result<T> = std::result::Result<T, Failure>;

/// The kit's failure, as a type of this crate: `?` turns errors of
/// `russh-sftp` into it, which can't be said of a type of another crate.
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

impl From<xcmd_plugin_kit::Failure> for Failure {
    fn from(error: xcmd_plugin_kit::Failure) -> Self {
        Self::new(error.code, error.message)
    }
}

impl From<Failure> for xcmd_plugin_kit::Failure {
    fn from(error: Failure) -> Self {
        Self::new(error.code, error.message)
    }
}

/// A running request (the kit's), with how far a copy within the server is.
struct Job {
    job: xcmd_plugin_kit::Job,
    copying: Option<Copying>,
}

impl Deref for Job {
    type Target = xcmd_plugin_kit::Job;

    fn deref(&self) -> &Self::Target {
        &self.job
    }
}

impl DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.job
    }
}

/// The progress of a copy within the server, told a few times a second.
struct Copying {
    done: u64,
    total: u64,
    bytes: u64,
    total_bytes: u64,
    skipped: u64,
    current: String,
    last: Mutex<Option<Instant>>,
}

impl Job {
    fn new(job: xcmd_plugin_kit::Job) -> Self {
        Self { job, copying: None }
    }

    /// `bytes` of the file being written are sent.
    fn sent(&self, bytes: u64) {
        self.uploaded(bytes);
        self.copied(bytes, false);
    }

    /// `part` bytes of the current file of a copy are written; tells xcmd if
    /// it is time to, or `now`.
    fn copied(&self, part: u64, now: bool) {
        let Some(copying) = &self.copying else { return };
        let mut last = copying.last.lock().unwrap();
        if !now && last.is_some_and(|at| at.elapsed() < Duration::from_millis(200)) {
            return;
        }
        *last = Some(Instant::now());
        send(Response::Progress {
            id: self.id,
            done: copying.done,
            total: Some(copying.total),
            bytes: (copying.bytes + part).min(copying.total_bytes),
            total_bytes: Some(copying.total_bytes),
            current: Some(copying.current.clone()),
            skipped: copying.skipped,
            waiting: None,
        });
    }
}

#[derive(Default)]
struct Sftp {
    clients: sftp::Clients,
    writes: sftp::Writes,
}

impl Plugin for Sftp {
    fn program(&self) -> &'static str {
        "xcmd-plugin-sftp"
    }

    fn info(&self) -> PluginInfo {
        sftp::info()
    }

    /// Writes are staged in the order their chunks come.
    fn immediate(&self, request: Request) -> Option<Request> {
        let id = request.id();
        let staged = match request {
            Request::WriteBegin {
                path,
                size,
                revision,
                mtime,
                ..
            } => sftp::stage_write(&self.writes, id, path, size, revision, mtime).map(|()| 0),
            Request::WriteChunk { offset, data, .. } => {
                sftp::stage_chunk(&self.writes, id, offset, &data)
            }
            Request::WriteAbort { .. } => {
                if self.cancel_immediate(id) {
                    sftp::done(id, None, None);
                } else {
                    send(Response::error(
                        id,
                        code::NOT_FOUND,
                        "Write transaction not found",
                    ));
                }
                return None;
            }
            request => return Some(request),
        };
        send(match staged {
            Ok(offset) => Response::WriteReady { id, offset },
            Err(error) => error.response(id),
        });
        None
    }

    fn cancel_immediate(&self, target: u64) -> bool {
        self.writes.lock().unwrap().remove(&target).is_some()
    }

    // Dropping an in-flight mutation can hide its result. Network operations
    // finish first; cancellation is checked between operations instead.
    async fn handle(
        self: Arc<Self>,
        request: Request,
        job: xcmd_plugin_kit::Job,
    ) -> xcmd_plugin_kit::Result<()> {
        sftp::handle(request, &self.clients, &self.writes, &mut Job::new(job)).await?;
        Ok(())
    }
}

fn main() -> io::Result<()> {
    xcmd_plugin_kit::run(Sftp::default())
}
