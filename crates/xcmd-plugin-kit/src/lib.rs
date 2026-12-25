//! What Cross Commander's network plugins (SFTP, SQL Server) share: the
//! request loop on stdin/stdout ([`run`]), a running request with its forms
//! and cancellation ([`Job`]), saved connections in `xcmd.toml`
//! ([`connections`]), passwords in the OS credential store
//! ([`credentials`]), and SSH servers (`ssh`).

pub mod connections;
pub mod credentials;
#[cfg(feature = "server")]
pub mod server;
pub mod settings;
#[cfg(feature = "sql")]
pub mod sql;
#[cfg(feature = "ssh")]
pub mod ssh;
#[cfg(feature = "tls")]
pub mod tls;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use xcmd_protocol::{ask, code, Choice, FormField, FormSection, ItemInfo, PluginInfo, Request, Response, UploadProgress};

pub type Result<T> = std::result::Result<T, Failure>;

/// Why a request failed: an error `code` (see [`xcmd_protocol::code`]) and
/// the message shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn cancelled() -> Self {
        Self::new(code::CANCELLED, "Cancelled")
    }

    pub fn response(self, id: u64) -> Response {
        Response::error(id, self.code, self.message)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::new("io", error.to_string())
    }
}

/// A server certificate that didn't verify: its SHA-256 fingerprint
/// (`AB:CD:…`) and why, to show the user (see `tls`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub fingerprint: String,
    pub reason: String,
}

/// The user's answer to a form: the choice made and the fields' values.
/// The values are wiped when it is dropped (they may be passwords).
pub struct Answer {
    pub q: u64,
    pub choice: String,
    pub values: BTreeMap<String, String>,
    /// For the rest too (an answer to a question, not to a form).
    pub all: bool,
}

impl Drop for Answer {
    fn drop(&mut self) {
        for value in self.values.values_mut() {
            zeroize::Zeroize::zeroize(value);
        }
    }
}

/// A running request: its id, whether it was cancelled, the answers to its
/// forms, and (for a session such as a shell) the requests addressed to it.
pub struct Job {
    pub id: u64,
    cancelled: watch::Receiver<bool>,
    answers: mpsc::UnboundedReceiver<Answer>,
    q: u64,
    /// The requests sent to this session (`shell_input`, …), if it is one.
    pub commands: Option<mpsc::Receiver<Request>>,
    /// Of a write xcmd wants to hear about.
    upload: Option<UploadProgress>,
    /// The answer given for the rest of the questions about items that are
    /// there already.
    always: Option<String>,
}

impl Job {
    /// A job run without [`run`] (tests): its handle cancels it, answers
    /// its forms and sends it requests as to a session.
    pub fn detached(id: u64) -> (Job, JobHandle) {
        let (cancel, cancelled) = watch::channel(false);
        let (answer, answers) = mpsc::unbounded_channel();
        let (command, commands) = mpsc::channel(64);
        (Job { id, cancelled, answers, q: 0, commands: Some(commands), upload: None, always: None }, JobHandle { cancel, answer, command })
    }

    /// `bytes` of the file being written are sent (all told, not since the
    /// last time); tells xcmd, if it wants to know.
    pub fn uploaded(&self, bytes: u64) {
        if let Some(progress) = self.upload.as_ref().and_then(|upload| upload.sent(bytes)) {
            send(progress);
        }
    }

    /// From now on, [`Job::uploaded`] tells xcmd how far the write is.
    pub fn report_upload(&mut self, upload: Option<UploadProgress>) {
        self.upload = upload;
    }

    /// How many questions it has asked (forms, `unlock`, items that are
    /// there already).
    pub fn asked(&self) -> u64 {
        self.q
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// `Err(cancelled)` once the request was cancelled.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Failure::cancelled()) } else { Ok(()) }
    }

    /// Resolves when the request is cancelled.
    pub async fn cancelled(&mut self) {
        while !*self.cancelled.borrow() {
            if self.cancelled.changed().await.is_err() {
                // No one can cancel it any more.
                std::future::pending::<()>().await;
            }
        }
    }

    /// Whether `name` (`src`) replaces what is there already (`dst`): asks,
    /// unless an answer was given for the rest.
    pub async fn replaces(&mut self, name: &str, src: ItemInfo, dst: ItemInfo) -> Result<bool> {
        if let Some(choice) = &self.always {
            return Ok(ask::replaces(choice, src, Some(dst)));
        }
        self.check()?;
        self.q += 1;
        let (message, choices) = ask::exists(name, src, Some(dst));
        send(Response::Ask {
            id: self.id,
            q: self.q,
            kind: ask::EXISTS.into(),
            name: name.to_owned(),
            message,
            choices,
            all: true,
            src: Some(src),
            dst: Some(dst),
        });
        loop {
            tokio::select! {
                _ = self.cancelled.changed() => return Err(Failure::cancelled()),
                answer = self.answers.recv() => {
                    let answer = answer.ok_or_else(Failure::cancelled)?;
                    if answer.q == self.q {
                        if answer.all {
                            self.always = Some(answer.choice.clone());
                        }
                        return Ok(ask::replaces(&answer.choice, src, Some(dst)));
                    }
                }
            }
        }
    }

    /// The key of the passwords saved in files (portable xcmd): asks xcmd,
    /// which asks the user for the master password if it must. `None`: not
    /// given (cancelled, or passwords aren't saved here).
    pub async fn unlock(&mut self) -> Result<Option<xcmd_core::secrets::Key>> {
        self.check()?;
        self.q += 1;
        send(Response::Unlock { id: self.id, q: self.q });
        loop {
            tokio::select! {
                _ = self.cancelled.changed() => return Err(Failure::cancelled()),
                answer = self.answers.recv() => {
                    let answer = answer.ok_or_else(Failure::cancelled)?;
                    if answer.q == self.q {
                        return Ok(answer.values.get("key").and_then(|k| xcmd_core::secrets::decode_key(k)));
                    }
                }
            }
        }
    }

    /// Shows a form and waits for the answer. Cancelling the form (or the
    /// request) is `Err(cancelled)`.
    pub async fn form(&mut self, title: &str, message: String, fields: Vec<FormField>, choices: Vec<Choice>) -> Result<Answer> {
        self.form_with(title, message, Vec::new(), fields, choices).await
    }

    /// [`Job::form`] with `sections` that some of its fields are in.
    pub async fn form_with(
        &mut self,
        title: &str,
        message: String,
        sections: Vec<FormSection>,
        fields: Vec<FormField>,
        choices: Vec<Choice>,
    ) -> Result<Answer> {
        self.check()?;
        self.q += 1;
        send(Response::Form { id: self.id, q: self.q, title: title.into(), message, sections, fields, choices });
        loop {
            tokio::select! {
                _ = self.cancelled.changed() => return Err(Failure::cancelled()),
                answer = self.answers.recv() => {
                    let answer = answer.ok_or_else(Failure::cancelled)?;
                    if answer.q == self.q {
                        return Ok(answer);
                    }
                }
            }
        }
    }
}

/// The other end of a [`Job::detached`] job: cancels it, answers its forms.
pub struct JobHandle {
    cancel: watch::Sender<bool>,
    answer: mpsc::UnboundedSender<Answer>,
    command: mpsc::Sender<Request>,
}

impl JobHandle {
    pub fn cancel(&self) {
        let _ = self.cancel.send(true);
    }

    /// Leaves the job with the answers it has: a question past them is
    /// cancelled.
    pub fn leave(self) {
        // Dropping it would count as cancelling the job.
        std::mem::forget(self.cancel);
    }

    /// Sends it a request, as [`run`] does to a session.
    pub fn command(&self, request: Request) {
        let _ = self.command.try_send(request);
    }

    /// Answers the job's `unlock` number `q` with `key` (or none).
    pub fn unlock_answer(&self, q: u64, key: Option<&xcmd_core::secrets::Key>) {
        let values = key.map(|k| ("key".to_owned(), xcmd_core::secrets::encode_key(k))).into_iter().collect();
        let _ = self.answer.send(Answer { q, choice: "unlock".into(), values, all: false });
    }

    /// Answers its question number `q` about an item that is there already.
    pub fn choose(&self, q: u64, choice: &str, all: bool) {
        let _ = self.answer.send(Answer { q, choice: choice.to_owned(), values: BTreeMap::new(), all });
    }

    pub fn answer(&self, q: u64, choice: &str, values: &[(&str, &str)]) {
        let values = values.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let _ = self.answer.send(Answer { q, choice: choice.to_owned(), values, all: false });
    }
}

/// A required text field of a form.
pub fn field(key: &str, label: &str, value: &str) -> FormField {
    FormField { key: key.into(), label: label.into(), value: value.into(), secret: false, required: true, ..Default::default() }
}

/// Where [`send`] writes in tests (see [`capture`]); stdout otherwise.
static CAPTURED: std::sync::OnceLock<std::sync::Mutex<Option<Sink>>> = std::sync::OnceLock::new();

/// Responses collected instead of sent (tests).
pub type Sink = Arc<std::sync::Mutex<Vec<Response>>>;

/// Sends a response to xcmd (one line on stdout). If xcmd is gone, exits.
pub fn send(response: Response) {
    if let Some(sink) = CAPTURED.get().and_then(|c| c.lock().unwrap().clone()) {
        sink.lock().unwrap().push(response);
        return;
    }
    let mut line = response.to_line();
    line.push('\n');
    let mut stdout = io::stdout().lock();
    if stdout.write_all(line.as_bytes()).and_then(|_| stdout.flush()).is_err() {
        std::process::exit(0);
    }
}

/// Tests: from now on [`send`] collects responses here instead of writing
/// them (in every thread; tests using it run one at a time, see
/// [`capture_lock`]).
pub fn capture() -> Sink {
    let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
    *CAPTURED.get_or_init(Default::default).lock().unwrap() = Some(sink.clone());
    sink
}

/// Tests that [`capture`] responses hold this, so they don't mix.
pub fn capture_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A plugin's requests, as [`run`] hands them over.
pub trait Plugin: Send + Sync + 'static {
    /// Its name in messages on stderr (`xcmd-plugin-sftp`).
    fn program(&self) -> &'static str;

    /// What it answers to `hello`.
    fn info(&self) -> PluginInfo;

    /// Requests it answers at once, in the order they come, before any
    /// other is started (staged writes). Returns those it doesn't.
    fn immediate(&self, request: Request) -> Option<Request> {
        Some(request)
    }

    /// Requests that open a session (a shell, an open table), to which
    /// later requests are sent (see [`Plugin::session_of`]).
    fn is_session(&self, request: &Request) -> bool {
        matches!(request, Request::ShellOpen { .. } | Request::RowsOpen { .. })
    }

    /// The session a request is for: a shell's controls carry its id, a
    /// table's fetches name it as `target`. None: not for a session.
    fn session_of(&self, request: &Request) -> Option<u64> {
        match *request {
            Request::ShellInput { id, .. } | Request::ShellResize { id, .. } | Request::ShellCd { id, .. } => Some(id),
            Request::RowsFetch { target, .. } | Request::Cell { target, .. } => Some(target),
            _ => None,
        }
    }

    /// Cancels something [`Plugin::immediate`] holds for request `target`
    /// (no job runs it); true if there was such a thing.
    fn cancel_immediate(&self, _target: u64) -> bool {
        false
    }

    /// Does one request; an error is sent as its answer.
    fn handle(self: Arc<Self>, request: Request, job: Job) -> impl Future<Output = Result<()>> + Send;
}

struct Running {
    cancelled: watch::Sender<bool>,
    answers: mpsc::UnboundedSender<Answer>,
    commands: Option<mpsc::Sender<Request>>,
}

/// Reads requests from stdin until it closes, and runs each in its own
/// task, as the protocol allows; answers `hello`, `cancel` and
/// `form_answer` itself.
pub fn run<P: Plugin>(plugin: P) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let plugin = Arc::new(plugin);
    let mut jobs: HashMap<u64, Running> = HashMap::new();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let program = plugin.program();
    for line in io::stdin().lock().lines() {
        let line = zeroize::Zeroizing::new(line?);
        if line.trim().is_empty() {
            continue;
        }
        while let Ok(id) = finished_rx.try_recv() {
            jobs.remove(&id);
        }
        let Ok(request) = Request::from_line(&line) else {
            eprintln!("{program}: malformed protocol request");
            continue;
        };
        if let Some(session) = plugin.session_of(&request) {
            let id = request.id();
            match jobs.get(&session) {
                Some(Running { commands: Some(commands), cancelled, .. }) => {
                    if commands.blocking_send(request).is_err() {
                        let _ = cancelled.send(true);
                        send(Response::error(id, "session", "The session's control channel closed"));
                    }
                }
                Some(running) if session == id => {
                    let _ = running.cancelled.send(true);
                    send(Response::error(id, code::UNSUPPORTED, "The request is not a session"));
                }
                Some(_) => send(Response::error(id, code::UNSUPPORTED, "The target is not a session")),
                None => send(Response::error(id, code::NOT_FOUND, "Session not found")),
            }
            continue;
        }
        match request {
            Request::Hello { id, protocol } => {
                if protocol != xcmd_protocol::PROTOCOL_VERSION {
                    send(Response::error(id, code::UNSUPPORTED, "Unsupported protocol version"));
                } else {
                    send(Response::Hello { id, info: Box::new(plugin.info()) });
                }
            }
            Request::Cancel { id, target } => {
                if let Some(running) = jobs.get(&target) {
                    let _ = running.cancelled.send(true);
                } else if plugin.cancel_immediate(target) {
                    send(Failure::cancelled().response(target));
                } else {
                    // Perhaps something a session runs (a table's fetch):
                    // the sessions are told; the one it is ends it.
                    for commands in jobs.values().filter_map(|r| r.commands.as_ref()) {
                        let _ = commands.try_send(Request::Cancel { id, target });
                    }
                }
            }
            Request::FormAnswer { target, q, choice, values, .. } => {
                if let Some(running) = jobs.get(&target) {
                    if running.answers.send(Answer { q, choice, values, all: false }).is_err() {
                        eprintln!("{program}: request {target} no longer accepts answers");
                    }
                }
            }
            Request::UnlockAnswer { target, q, key, .. } => {
                if let Some(running) = jobs.get(&target) {
                    let values = key.into_iter().map(|k| ("key".to_owned(), k)).collect();
                    let _ = running.answers.send(Answer { q, choice: "unlock".into(), values, all: false });
                }
            }
            Request::Answer { target, q, choice, all, .. } => {
                if let Some(running) = jobs.get(&target) {
                    let _ = running.answers.send(Answer { q, choice, values: BTreeMap::new(), all });
                }
            }
            request => {
                let Some(request) = plugin.immediate(request) else { continue };
                let id = request.id();
                if jobs.contains_key(&id) {
                    send(Response::error(id, code::INVALID_PATH, "Request ID is already in use"));
                    continue;
                }
                let (cancelled, cancellation) = watch::channel(false);
                let (answers, receiver) = mpsc::unbounded_channel();
                let session = plugin.is_session(&request);
                let (commands, command_receiver) = if session {
                    let (tx, rx) = mpsc::channel(64);
                    (Some(tx), Some(rx))
                } else {
                    (None, None)
                };
                jobs.insert(id, Running { cancelled, answers, commands });
                let plugin = plugin.clone();
                let finished = finished_tx.clone();
                runtime.spawn(async move {
                    let job = Job { id, cancelled: cancellation, answers: receiver, q: 0, commands: command_receiver, upload: None, always: None };
                    if let Err(error) = plugin.handle(request, job).await {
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
