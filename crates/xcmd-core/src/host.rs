//! Runs a plugin process and talks to it.
//!
//! Requests are written to the plugin's stdin from the caller's thread (each
//! is one short line). Responses are read on a background thread and queued;
//! the UI drains the queue every frame. The `waker` is called when new
//! responses arrive after the queue was last drained, so the UI can sleep
//! while nothing happens and still react immediately.

use std::io::{self, BufRead, BufReader, Write};
use std::collections::HashMap;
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
    /// The plugin closed its stdout (crashed or exited).
    Exited,
}

pub struct PluginHost {
    pub info: PluginInfo,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    events: Mutex<Receiver<HostEvent>>,
    wake_pending: Arc<AtomicBool>,
    replies: Arc<Mutex<HashMap<u64, Sender<Response>>>>,
    snapshot: Option<NamedTempFile>,
    ranges: Option<crate::range::RangeServer>,
}

pub struct Replies {
    host: Arc<PluginHost>,
    id: u64,
    receiver: Receiver<Response>,
    finished: bool,
}

impl Replies {
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Response, RecvTimeoutError> {
        let response = self.receiver.recv_timeout(timeout)?;
        self.finished = matches!(response, Response::Done { .. } | Response::Error { .. });
        Ok(response)
    }
}

impl Drop for Replies {
    fn drop(&mut self) {
        self.host.replies.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        if !self.finished {
            self.host.cancel(self.id);
        }
    }
}

impl PluginHost {
    /// Starts the plugin described by `cmd` and performs the `hello`
    /// handshake.
    pub fn spawn(mut cmd: Command, waker: Waker) -> io::Result<Self> {
        Self::spawn_inner(&mut cmd, waker, None, None)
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
        let replies: Arc<Mutex<HashMap<u64, Sender<Response>>>> = Arc::default();
        let subscriptions = replies.clone();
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
                        let subscriptions = subscriptions.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(sender) = subscriptions.get(&r.id()) {
                            let _ = sender.send(r);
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
                Ok(HostEvent::Response(_)) => continue,
                Ok(HostEvent::Exited) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("plugin exited during handshake"));
                }
                Err(RecvTimeoutError::Timeout) => continue,
            }
        };

        Ok(PluginHost {
            info,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child.0.take().expect("starting child")),
            events: Mutex::new(rx),
            wake_pending,
            replies,
            snapshot: None,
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

    /// Starts a ZIP provider backed by a revision-pinned plugin source.
    pub fn spawn_with_ranges(mut cmd: Command, source: crate::view::source::PluginFile, cancelled: Arc<AtomicBool>, waker: Waker) -> io::Result<Self> {
        let ranges = crate::range::RangeServer::start(source, cancelled.clone())?;
        cmd.arg("--range");
        let mut host = Self::spawn_inner(&mut cmd, waker, Some(ranges.config()), Some(&cancelled))?;
        host.ranges = Some(ranges);
        Ok(host)
    }

    /// Opens an independent handle to this provider's immutable snapshot.
    pub fn snapshot(&self, cancelled: Arc<AtomicBool>) -> io::Result<std::fs::File> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Archive edit cancelled"));
        }
        if let Some(snapshot) = &self.snapshot {
            snapshot.reopen()
        } else if let Some(ranges) = &self.ranges {
            ranges.snapshot(cancelled)
        } else {
            Err(io::Error::new(io::ErrorKind::Unsupported, "Provider has no snapshot"))
        }
    }

    pub fn next_id(&self) -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn send(&self, req: &Request) -> io::Result<()> {
        let mut line = req.to_line();
        line.push('\n');
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        stdin.write_all(line.as_bytes())?;
        stdin.flush()
    }

    /// Sends a request whose responses are consumed by a background worker.
    pub fn request(self: &Arc<Self>, req: &Request) -> io::Result<Replies> {
        let id = req.id();
        let (sender, receiver) = mpsc::channel();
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
        Ok(Replies { host: self.clone(), id, receiver, finished: false })
    }

    /// Sends a `cancel` for request `target` (best effort).
    pub fn cancel(&self, target: u64) {
        let _ = self.send(&Request::Cancel { id: self.next_id(), target });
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
