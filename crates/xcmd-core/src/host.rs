//! Runs a plugin process and talks to it.
//!
//! Requests are written to the plugin's stdin from the caller's thread (each
//! is one short line). Responses are read on a background thread and queued;
//! the UI drains the queue every frame. The `waker` is called when new
//! responses arrive after the queue was last drained, so the UI can sleep
//! while nothing happens and still react immediately.

use std::io::{self, BufRead, BufReader, Write};
use std::collections::{HashMap, HashSet};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use xcmd_protocol::{PluginInfo, Request, Response, PROTOCOL_VERSION};
use tempfile::NamedTempFile;

pub type Waker = Arc<dyn Fn() + Send + Sync>;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct Questions {
    cancelled: HashSet<u64>,
    forms: HashMap<u64, FormState>,
}

struct FormState {
    q: u64,
    active: bool,
    changed: Instant,
}

#[derive(Clone)]
enum Subscriber {
    Worker(Sender<Response>),
    Shell(mpsc::SyncSender<Response>),
}

impl Subscriber {
    /// Sends `response`; none is listening any more if the receiver is gone.
    fn send(&self, response: Response) {
        let _ = match self { Self::Worker(tx) => tx.send(response), Self::Shell(tx) => tx.send(response) };
    }
}

/// How a plugin that closed its output ended, for the error: its exit
/// status (a crash shows as its code), or that it is still running.
fn exit_status(child: Option<&mut Child>) -> String {
    let Some(child) = child else { return "no process".into() };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.to_string(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => return "still running, its output closed".into(),
            Err(e) => return format!("status unknown: {e}"),
        }
    }
}

struct StartingChild(Option<Child>);

impl Drop for StartingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Debug)]
pub enum HostEvent {
    Response(Response),
    /// A subscribed or cancelled request can no longer have an open form.
    RequestFinished(u64),
    /// The plugin closed its stdout (crashed or exited).
    Exited,
}

pub struct PluginHost {
    pub info: PluginInfo,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    events: Mutex<Receiver<HostEvent>>,
    event_tx: Sender<HostEvent>,
    waker: Waker,
    wake_pending: Arc<AtomicBool>,
    replies: Arc<Mutex<HashMap<u64, Subscriber>>>,
    questions: Arc<Mutex<Questions>>,
    snapshot: Option<NamedTempFile>,
    local: Option<(std::path::PathBuf, crate::mount::LocalVersion)>,
    ranges: Option<crate::range::RangeServer>,
}

pub struct Replies {
    host: Arc<PluginHost>,
    id: u64,
    receiver: Option<Receiver<Response>>,
    finished: bool,
}

impl Replies {
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Response, RecvTimeoutError> {
        let response = self.receiver.as_ref().expect("active reply receiver").recv_timeout(timeout)?;
        self.finished = matches!(response, Response::Done { .. } | Response::Error { .. });
        Ok(response)
    }

    /// Pause a worker's inactivity deadline while the user is answering a
    /// form, and grant a fresh interval after it has been answered.
    pub fn extend_deadline_for_form(&self, deadline: &mut Instant, timeout: Duration) {
        let questions = self.host.questions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(form) = questions.forms.get(&self.id) {
            let since = if form.active { Instant::now() } else { form.changed };
            *deadline = (*deadline).max(since + timeout);
        }
    }
}

impl Drop for Replies {
    fn drop(&mut self) {
        // Release stream backpressure before acquiring the plugin's input lock.
        drop(self.receiver.take());
        if !self.finished {
            self.host.cancel(self.id);
        }
        self.host.replies.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        self.host.questions.lock().unwrap_or_else(|e| e.into_inner()).forms.remove(&self.id);
    }
}

impl PluginHost {
    /// Starts the plugin described by `cmd` and performs the `hello`
    /// handshake.
    pub fn spawn(mut cmd: Command, waker: Waker) -> io::Result<Self> {
        Self::spawn_inner(&mut cmd, waker, None, None)
    }

    /// Starts a plugin while allowing its handshake to be cancelled.
    pub fn spawn_cancellable(mut cmd: Command, waker: Waker, cancelled: &AtomicBool) -> io::Result<Self> {
        Self::spawn_inner(&mut cmd, waker, None, Some(cancelled))
    }

    fn spawn_inner(cmd: &mut Command, waker: Waker, config: Option<&str>, cancelled: Option<&AtomicBool>) -> io::Result<Self> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = StartingChild(Some(cmd.spawn()?));
        let process = child.0.as_mut().expect("starting child");
        let mut stdin = process.stdin.take().ok_or_else(|| io::Error::other("plugin stdin unavailable"))?;
        let stdout = process.stdout.take().ok_or_else(|| io::Error::other("plugin stdout unavailable"))?;

        let (tx, rx) = mpsc::channel();
        let event_tx = tx.clone();
        let host_waker = waker.clone();
        let replies: Arc<Mutex<HashMap<u64, Subscriber>>> = Arc::default();
        let subscriptions = replies.clone();
        let questions = Arc::new(Mutex::new(Questions::default()));
        let reader_questions = questions.clone();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let pending = wake_pending.clone();
        thread::Builder::new().name("xcmd-plugin-reader".into()).spawn(move || {
            let mut reader = BufReader::with_capacity(256 * 1024, stdout);
            let mut buf = Vec::with_capacity(64 * 1024);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match Response::from_line(line) {
                    Ok(r) => {
                        if let Response::Form { id, q, .. } = &r {
                            let mut questions = reader_questions.lock().unwrap_or_else(|e| e.into_inner());
                            if !questions.cancelled.contains(id) {
                                questions.forms.insert(*id, FormState { q: *q, active: true, changed: Instant::now() });
                                if tx.send(HostEvent::Response(r)).is_err() { return; }
                                if !pending.swap(true, Ordering::AcqRel) { waker(); }
                            }
                            continue;
                        }
                        // The key of the saved passwords: xcmd answers, also
                        // inside a request a worker made (as with forms).
                        if matches!(r, Response::Unlock { .. }) {
                            if tx.send(HostEvent::Response(r)).is_err() { return; }
                            if !pending.swap(true, Ordering::AcqRel) { waker(); }
                            continue;
                        }
                        let subscriptions = subscriptions.lock().unwrap_or_else(|e| e.into_inner());
                        if matches!(r, Response::Done { .. } | Response::Error { .. }) {
                            let mut questions = reader_questions.lock().unwrap_or_else(|e| e.into_inner());
                            questions.cancelled.remove(&r.id());
                            if subscriptions.contains_key(&r.id()) {
                                if let Some(form) = questions.forms.get_mut(&r.id()) {
                                    form.active = false;
                                    form.changed = Instant::now();
                                }
                            } else {
                                questions.forms.remove(&r.id());
                            }
                        }
                        if let Some(sender) = subscriptions.get(&r.id()).cloned() {
                            let finished = matches!(r, Response::Done { .. } | Response::Error { .. });
                            let wake = finished
                                || matches!(r, Response::ShellData { .. } | Response::ShellCwd { .. } | Response::Schema { .. } | Response::RowsStatus { .. });
                            let id = r.id();
                            drop(subscriptions);
                            sender.send(r);
                            if finished {
                                let _ = tx.send(HostEvent::RequestFinished(id));
                            }
                            if wake && !pending.swap(true, Ordering::AcqRel) { waker(); }
                            continue;
                        }
                        drop(subscriptions);
                        if tx.send(HostEvent::Response(r)).is_err() {
                            return; // host dropped
                        }
                    }
                    Err(e) => {
                        eprintln!("xcmd: ignoring plugin message ({e})");
                        continue;
                    }
                }
                if !pending.swap(true, Ordering::AcqRel) {
                    waker();
                }
            }
            subscriptions.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let _ = tx.send(HostEvent::Exited);
            pending.store(true, Ordering::Release);
            waker();
        })?;

        if let Some(config) = config {
            writeln!(stdin, "{config}")?;
        }
        let hello = Request::Hello { id: 0, protocol: PROTOCOL_VERSION };
        writeln!(stdin, "{}", hello.to_line())?;
        stdin.flush()?;
        let timeout = if config.is_some() { Duration::from_secs(300) } else { HANDSHAKE_TIMEOUT };
        let mut deadline = Instant::now() + timeout;
        let info = loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Mount cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "plugin did not answer hello"));
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(HostEvent::Response(Response::Hello { info, .. })) => break *info,
                Ok(HostEvent::Response(Response::Progress { id: 0, .. })) => {
                    deadline = Instant::now() + timeout;
                }
                Ok(HostEvent::Response(Response::Error { message, .. })) => {
                    return Err(io::Error::other(format!("plugin refused hello: {message}")));
                }
                Ok(HostEvent::Response(_)) | Ok(HostEvent::RequestFinished(_)) => continue,
                Ok(HostEvent::Exited) | Err(RecvTimeoutError::Disconnected) => {
                    let status = exit_status(child.0.as_mut());
                    return Err(io::Error::other(format!("plugin exited during handshake ({status})")));
                }
                Err(RecvTimeoutError::Timeout) => continue,
            }
        };

        Ok(PluginHost {
            info,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child.0.take().expect("starting child")),
            events: Mutex::new(rx),
            event_tx,
            waker: host_waker,
            wake_pending,
            replies,
            questions,
            snapshot: None,
            local: None,
            ranges: None,
        })
    }

    /// Starts a provider with the snapshot path appended to its arguments.
    /// The private snapshot remains available until the last host reference
    /// is dropped, including references held by viewers and nested mounts.
    pub fn spawn_with_snapshot(mut cmd: Command, snapshot: NamedTempFile, waker: Waker) -> io::Result<Self> {
        cmd.arg(snapshot.path());
        let mut host = Self::spawn(cmd, waker)?;
        host.snapshot = Some(snapshot);
        Ok(host)
    }

    /// Starts a provider that reads the local file `path` in place, with the
    /// path appended to its arguments. The provider rejects reads after the
    /// file changes, or follows the changes (a disk image in use). One that
    /// can rewrite the file fails here if it is no longer `version` once the
    /// provider has indexed it.
    pub fn spawn_with_local(
        mut cmd: Command,
        path: &std::path::Path,
        version: crate::mount::LocalVersion,
        cancelled: &AtomicBool,
        waker: Waker,
    ) -> io::Result<Self> {
        cmd.arg(path);
        let mut host = Self::spawn_inner(&mut cmd, waker, None, Some(cancelled))?;
        if host.info.supports(xcmd_protocol::op::CONTAINER_REWRITE) && crate::mount::LocalVersion::of(path)? != version {
            return Err(io::Error::other("Source file changed while the archive was being opened"));
        }
        host.local = Some((path.to_owned(), version));
        Ok(host)
    }

    /// Starts a container provider backed by a revision-pinned plugin source.
    pub fn spawn_with_ranges(mut cmd: Command, source: crate::view::source::PluginFile, cancelled: Arc<AtomicBool>, waker: Waker) -> io::Result<Self> {
        let ranges = crate::range::RangeServer::start(source, cancelled.clone())?;
        let mut host = Self::spawn_inner(&mut cmd, waker, Some(ranges.config()), Some(&cancelled))?;
        host.ranges = Some(ranges);
        Ok(host)
    }

    /// Opens an independent handle to this provider's immutable snapshot
    /// (for a local file read in place, a copy of the version it indexed).
    pub fn snapshot(&self, cancelled: Arc<AtomicBool>) -> io::Result<std::fs::File> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Archive edit cancelled"));
        }
        let mut file = if let Some(snapshot) = &self.snapshot {
            snapshot.reopen()?
        } else if let Some((path, version)) = &self.local {
            crate::mount::pinned_local_snapshot(path, version, &cancelled)?.into_file()
        } else if let Some(ranges) = &self.ranges {
            ranges.snapshot(cancelled)?
        } else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "Provider has no snapshot"));
        };
        io::Seek::rewind(&mut file)?;
        Ok(file)
    }

    pub fn next_id(&self) -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn send(&self, req: &Request) -> io::Result<()> {
        let mut line = req.to_line();
        line.push('\n');
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let result = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush());
        if result.is_ok() {
            if let Request::FormAnswer { target, q, .. } = req {
                let mut questions = self.questions.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(form) = questions.forms.get_mut(target).filter(|form| form.q == *q && form.active) {
                    form.active = false;
                    form.changed = Instant::now();
                }
            }
        }
        if matches!(req, Request::FormAnswer { .. } | Request::UnlockAnswer { .. }) {
            // Best effort: clear the serialized copy (a password, a key)
            // even when the pipe fails.
            unsafe {
                for byte in line.as_bytes_mut() {
                    std::ptr::write_volatile(byte, 0);
                }
            }
        }
        result
    }

    /// Sends a request whose responses are consumed by a background worker.
    pub fn request(self: &Arc<Self>, req: &Request) -> io::Result<Replies> {
        let id = req.id();
        let (sender, receiver) = if matches!(req, Request::ShellOpen { .. }) {
            let (tx, rx) = mpsc::sync_channel(32);
            (Subscriber::Shell(tx), rx)
        } else {
            let (tx, rx) = mpsc::channel();
            (Subscriber::Worker(tx), rx)
        };
        let mut replies = self.replies.lock().unwrap_or_else(|e| e.into_inner());
        if replies.contains_key(&id) {
            return Err(io::Error::other("Plugin request ID is already in use"));
        }
        replies.insert(id, sender);
        drop(replies);
        if let Err(error) = self.send(req) {
            self.replies.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(error);
        }
        Ok(Replies { host: self.clone(), id, receiver: Some(receiver), finished: false })
    }

    /// Sends a `cancel` for request `target` (best effort).
    pub fn cancel(&self, target: u64) {
        let mut questions = self.questions.lock().unwrap_or_else(|e| e.into_inner());
        questions.cancelled.insert(target);
        questions.forms.remove(&target);
        let _ = self.event_tx.send(HostEvent::RequestFinished(target));
        drop(questions);
        let _ = self.send(&Request::Cancel { id: self.next_id(), target });
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            (self.waker)();
        }
    }

    /// Whether a queued form is still current for this request.
    pub fn is_form_active(&self, target: u64, q: u64) -> bool {
        self.questions.lock().unwrap_or_else(|e| e.into_inner())
            .forms.get(&target).is_some_and(|form| form.active && form.q == q)
    }

    /// Takes all responses received so far.
    pub fn drain(&self) -> Vec<HostEvent> {
        // Clear first: anything arriving after this point wakes the UI again.
        self.wake_pending.store(false, Ordering::Release);
        self.events.lock().unwrap_or_else(|e| e.into_inner()).try_iter().collect()
    }

    /// Blocks until at least one event is available (for tests and tools).
    pub fn wait(&self, timeout: Duration) -> Option<HostEvent> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).recv_timeout(timeout).ok()
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin that quits before answering `hello`.
    #[test]
    fn exiting_plugin_fixture() {
        if std::env::var_os("XCMD_TEST_EXIT_EARLY").is_some() {
            std::process::exit(3);
        }
    }

    #[test]
    fn a_plugin_that_exits_before_hello_reports_how_it_ended() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "host::tests::exiting_plugin_fixture", "--nocapture", "--"]);
        command.env("XCMD_TEST_EXIT_EARLY", "1");
        let Err(error) = PluginHost::spawn(command, Arc::new(|| {})) else { panic!("the plugin answered") };
        let message = error.to_string();
        assert!(message.starts_with("plugin exited during handshake ("), "{message}");
        assert!(message.contains('3'), "the exit code: {message}");
    }
}
