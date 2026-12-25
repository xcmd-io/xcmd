//! Local file system plugin for Cross Commander.
//!
//! Runs as a separate process speaking the JSON-lines protocol on
//! stdin/stdout. It is a library too, so the `xcmd` binary can embed it and
//! launch *itself* as the plugin process (`xcmd --plugin local`) when the
//! standalone `xcmd-plugin-local` executable is not around.

mod copy_data;
mod delete;
mod conditional_write;
mod job;
mod link;
mod paths;
mod queue;
mod renames;
mod roots;
mod size;
mod pe;
mod props;
pub mod trash;
mod transfer;

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use xcmd_protocol::{
    code, op, ColumnDef, ColumnType, DetailItem, Entry, Kind, NameRules, PluginInfo, Request, Response, Value,
    PROTOCOL_VERSION,
};

pub use paths::{normalize, Style};
pub use pe::file_version;

/// The first batch is sent early so the UI can paint something immediately.
const FIRST_BATCH: usize = 64;
const MAX_BATCH: usize = 2048;
const BATCH_INTERVAL: Duration = Duration::from_millis(40);

const VERSION_EXTS: &[&str] = &["dll", "exe", "sys", "ocx", "drv", "cpl", "scr", "efi", "mui", "ax", "node"];

type Jobs = Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>;
/// Where `answer`s go, by the request that asked.
type Answers = Arc<Mutex<HashMap<u64, Sender<job::Answer>>>>;

/// Writes one response line. If the host has gone away there is nobody left
/// to talk to, so the process exits.
pub(crate) fn send(resp: &Response) {
    let mut line = resp.to_line();
    line.push('\n');
    let mut out = io::stdout().lock();
    if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

/// Runs the plugin main loop until stdin is closed.
pub fn run() {
    let jobs: Jobs = Arc::default();
    let answers: Answers = Arc::default();
    let mut writes = HashMap::<u64, conditional_write::StagedWrite>::new();
    let stdin = io::stdin();
    let mut line = String::new();
    let mut input = stdin.lock();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let req = match Request::from_line(text) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("xcmd-plugin-local: bad request ({e}): {text}");
                continue;
            }
        };
        match req {
            Request::Hello { id, .. } => send(&Response::Hello { id, info: Box::new(info()) }),
            Request::List { id, path, base } => {
                spawn_job(&jobs, id, move |cancel| list(id, &path, base.as_deref(), cancel))
            }
            Request::Details { id, path, names, columns } => {
                spawn_job(&jobs, id, move |cancel| details(id, &path, &names, &columns, cancel))
            }
            Request::Mkdir { id, path, name } => spawn_job(&jobs, id, move |_| mkdir(id, &path, &name)),
            Request::Link { id, path, name, target, hard } => {
                spawn_job(&jobs, id, move |_| link::link(id, &path, &name, &target, hard))
            }
            Request::Rename { id, path, name, to } => spawn_job(&jobs, id, move |_| rename(id, &path, &name, &to)),
            Request::Renames { id, path, steps } => {
                let (tx, rx) = mpsc::channel();
                answers.lock().unwrap().insert(id, tx);
                let answers = answers.clone();
                spawn_job(&jobs, id, move |cancel| {
                    renames::run(id, &path, &steps, cancel, rx);
                    answers.lock().unwrap().remove(&id);
                })
            }
            Request::Delete { id, path, names, trash } => {
                let (tx, rx) = mpsc::channel();
                answers.lock().unwrap().insert(id, tx);
                let answers = answers.clone();
                spawn_job(&jobs, id, move |cancel| {
                    delete::run(id, &path, &names, trash, cancel, rx);
                    answers.lock().unwrap().remove(&id);
                })
            }
            Request::Copy { id, path, names, dst, rename_to, move_items } => {
                let (tx, rx) = mpsc::channel();
                answers.lock().unwrap().insert(id, tx);
                let answers = answers.clone();
                spawn_job(&jobs, id, move |cancel| {
                    let req = transfer::Request { dir: &path, names: &names, dst: &dst, rename_to: rename_to.as_deref(), move_items };
                    transfer::run(id, req, cancel, rx);
                    answers.lock().unwrap().remove(&id);
                })
            }
            Request::Props { id, path, names } => spawn_job(&jobs, id, move |cancel| props::props(id, &path, &names, cancel)),
            Request::SetProps { id, path, names, set, recurse } => {
                let (tx, rx) = mpsc::channel();
                answers.lock().unwrap().insert(id, tx);
                let answers = answers.clone();
                spawn_job(&jobs, id, move |cancel| {
                    props::set_props(id, &path, &names, &set, recurse, cancel, rx);
                    answers.lock().unwrap().remove(&id);
                })
            }
            Request::Principals { id, kind, prefix, .. } => spawn_job(&jobs, id, move |_| props::principals(id, &kind, &prefix)),
            Request::Answer { target, q, choice, all, .. } => {
                if let Some(tx) = answers.lock().unwrap().get(&target) {
                    let _ = tx.send((q, choice, all));
                }
            }
            Request::FormAnswer { id, .. } =>
                send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"form_answer\"")),
            // It never asks for the key of saved passwords.
            Request::UnlockAnswer { .. } => {}
            Request::Cancel { target, .. } => {
                if writes.remove(&target).is_some() {
                    send(&Response::error(target, code::CANCELLED, "Write cancelled"));
                } else if let Some(flag) = jobs.lock().unwrap().get(&target) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            Request::Roots { id } => spawn_job(&jobs, id, move |_| roots::run(id)),
            Request::Size { id, path, names, subfolders } => spawn_job(&jobs, id, move |cancel| size::run(id, &path, &names, subfolders, cancel)),
            Request::Read { id, .. } => send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"read\"")),
            Request::WriteCompareBegin { id, path, expected_size, size } => {
                if writes.contains_key(&id) || jobs.lock().unwrap().contains_key(&id) {
                    send(&Response::error(id, code::INVALID_PATH, "Request ID is already in use"));
                } else {
                    match conditional_write::StagedWrite::new(&path, expected_size, size) {
                        Ok(write) => {
                            writes.insert(id, write);
                            send(&Response::WriteReady { id, offset: 0 });
                        }
                        Err(error) => send_write_error(id, error),
                    }
                }
            }
            Request::WriteChunk { id, offset, data } => {
                let result = writes.get_mut(&id)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "No staged write"))
                    .and_then(|write| write.chunk(offset, &data));
                match result {
                    Ok(offset) => send(&Response::WriteReady { id, offset }),
                    Err(error) => { writes.remove(&id); send_write_error(id, error); }
                }
            }
            Request::WriteCommit { id, .. } => {
                if let Some(write) = writes.remove(&id) {
                    spawn_job(&jobs, id, move |cancel| match write.commit(cancel) {
                        Ok(()) => send(&Response::Done { id, path: None, parent: None, name: None }),
                        Err(error) => send_write_error(id, error),
                    });
                } else {
                    send(&Response::error(id, code::INVALID_PATH, "No staged write"));
                }
            }
            Request::WriteAbort { id } => {
                if writes.remove(&id).is_some() {
                    send(&Response::Done { id, path: None, parent: None, name: None });
                } else if let Some(flag) = jobs.lock().unwrap().get(&id) {
                    flag.store(true, Ordering::Release);
                } else {
                    send(&Response::error(id, code::INVALID_PATH, "No staged write"));
                }
            }
            Request::ShellOpen { id, .. } | Request::ShellInput { id, .. }
            | Request::ShellResize { id, .. } | Request::ShellCd { id, .. } =>
                send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"shell\"")),
            Request::WriteBegin { id, .. }
            | Request::ContainerBegin { id, .. } | Request::ContainerCommit { id, .. }
            | Request::ContainerRead { id, .. } | Request::ContainerAbort { id, .. }
            | Request::RemoveIfRevision { id, .. } | Request::RemoveEmptyDir { id, .. } =>
                send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"write\"")),
            Request::SetMtime { id, .. } =>
                send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"set_mtime\"")),
            // It lists no actions with its places.
            Request::RootAction { id, .. } => send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"root_action\"")),
            // Drives are in the system's order.
            Request::Reorder { id, .. } => send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"reorder\"")),
            Request::RowsOpen { id, .. } | Request::RowsFetch { id, .. } | Request::Cell { id, .. } => {
                send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"rows\""))
            }
            Request::Unknown { id, op } => {
                send(&Response::error(id, code::UNSUPPORTED, format!("unsupported operation {op:?}")))
            }
        }
    }
    // stdin closed: let running jobs finish writing their answers.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !jobs.lock().unwrap().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

fn send_write_error(id: u64, error: io::Error) {
    let code = match error.kind() {
        io::ErrorKind::Interrupted => Some(code::CANCELLED),
        io::ErrorKind::NotFound => Some(code::NOT_FOUND),
        io::ErrorKind::PermissionDenied => Some(code::ACCESS_DENIED),
        io::ErrorKind::AlreadyExists => Some(code::EXISTS),
        io::ErrorKind::InvalidInput => Some(code::INVALID_PATH),
        _ => None,
    };
    send(&Response::Error { id, code: code.map(str::to_owned), message: error.to_string() });
}

fn spawn_job(jobs: &Jobs, id: u64, f: impl FnOnce(&AtomicBool) + Send + 'static) {
    let flag = Arc::new(AtomicBool::new(false));
    jobs.lock().unwrap().insert(id, flag.clone());
    let running = jobs.clone();
    let spawned = thread::Builder::new().name(format!("job-{id}")).spawn(move || {
        f(&flag);
        running.lock().unwrap().remove(&id);
    });
    if let Err(e) = spawned {
        jobs.lock().unwrap().remove(&id);
        send(&Response::Error { id, message: format!("cannot start worker: {e}"), code: None });
    }
}

pub fn info() -> PluginInfo {
    PluginInfo {
        props: props::decls(),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: roots::columns(),
        name: "Local files".into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: std::path::MAIN_SEPARATOR.to_string(),
        home: home_dir(),
        root_name: Some("Drives".into()),
        root_icon: Some(xcmd_protocol::root_icon::COMPUTER.into()),
        columns: columns(),
        ops: [op::MKDIR, op::SYMLINK, op::HARDLINK, op::RENAME, op::RENAMES, op::DELETE, op::TRASH, op::COPY, op::MOVE, op::ROOTS, op::SIZE, op::SIZE_SUBFOLDERS, op::WRITE_COMPARE]
            .iter()
            .chain(props::ops())
            .map(|o| o.to_string())
            .collect(),
        names: name_rules(),
        local: true,
        container: None,
        package: Some("local".into()),
        contribution: Some("files".into()),
        roles: vec!["filesystem".into()],
        actions: Vec::new(),
    }
}

/// The names this file system accepts. Windows: no `<>:"/\|?*`, no device
/// names (`CON`, `nul.txt`…), no trailing dot or space; names are
/// case-insensitive. macOS (APFS/HFS+ by default) is case-insensitive too;
/// elsewhere only `/` is excluded. 255 characters at most everywhere.
pub fn name_rules() -> NameRules {
    if cfg!(windows) {
        let devices = ["CON", "PRN", "AUX", "NUL"].iter().map(|s| s.to_string());
        let ports = (1..=9).flat_map(|i| [format!("COM{i}"), format!("LPT{i}")]);
        NameRules {
            forbidden: "<>:\"/\\|?*".into(),
            reserved: devices.chain(ports).collect(),
            no_trailing: ". ".into(),
            max_len: Some(255),
            case_sensitive: false,
        }
    } else {
        NameRules { max_len: Some(255), case_sensitive: !cfg!(target_os = "macos"), ..NameRules::basic("/") }
    }
}

/// Name, Ext, Version (only for executables, read on demand; hidden at
/// first), Size, Modified, Attributes (hidden at first).
/// Items carry the inline ones positionally: `[size, modified, attrs]`.
pub fn columns() -> Vec<ColumnDef> {
    vec![
        ColumnDef::new("name", "Name", ColumnType::Name),
        ColumnDef { width: Some(56.0), ..ColumnDef::new("ext", "Ext", ColumnType::Ext) },
        // Hidden until the user shows it: most folders have no executables.
        ColumnDef {
            width: Some(96.0),
            visible: false,
            lazy: true,
            exts: VERSION_EXTS.iter().map(|s| s.to_string()).collect(),
            ..ColumnDef::new("version", "Version", ColumnType::Version)
        },
        ColumnDef { width: Some(72.0), ..ColumnDef::new("size", "Size", ColumnType::Size) },
        ColumnDef { width: Some(118.0), ..ColumnDef::new("modified", "Modified", ColumnType::DateTime) },
        // `rahs` on Windows, `rwxr-xr-x` elsewhere; shown when the user wants it.
        ColumnDef {
            width: Some(if cfg!(windows) { 48.0 } else { 84.0 }),
            visible: false,
            ..ColumnDef::new("attrs", "Attributes", ColumnType::Text)
        },
    ]
}

/// The Attributes column: Read-only, Archive, Hidden and System as
/// `rahs` (a dash for each that is off) on Windows; the permissions as
/// `rwxr-xr-x` elsewhere.
fn attrs_text(m: &fs::Metadata) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let a = m.file_attributes();
        [(0x1, 'r'), (0x20, 'a'), (0x2, 'h'), (0x4, 's')].iter().map(|&(bit, c)| if a & bit != 0 { c } else { '-' }).collect()
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        xcmd_protocol::mode_text(m.mode() & 0o7777)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = m;
        String::new()
    }
}

fn home_dir() -> String {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    match std::env::var(var) {
        Ok(h) if !h.is_empty() => h,
        _ => {
            if cfg!(windows) {
                "C:\\".into()
            } else {
                "/".into()
            }
        }
    }
}

/// Parent of `path` in this plugin's path space. On Windows the parent of a
/// drive root (`C:\`) is `""`, the virtual list of drives; a share
/// (`\\server\share`) is in its server (`\\server`), and a server in `""`.
pub fn parent_of(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    if cfg!(windows) {
        if let Some(p) = paths::unc_root_parent(path) {
            return Some(p);
        }
    }
    match Path::new(path).parent() {
        Some(p) => Some(p.to_string_lossy().into_owned()),
        None if cfg!(windows) => Some(String::new()),
        None => None,
    }
}

struct Batcher {
    id: u64,
    items: Vec<Entry>,
    last: Instant,
    sent_any: bool,
}

impl Batcher {
    fn new(id: u64) -> Self {
        Batcher { id, items: Vec::with_capacity(FIRST_BATCH), last: Instant::now(), sent_any: false }
    }

    fn push(&mut self, e: Entry) {
        self.items.push(e);
        let limit = if self.sent_any { MAX_BATCH } else { FIRST_BATCH };
        if self.items.len() >= limit || self.last.elapsed() >= BATCH_INTERVAL {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let items = std::mem::replace(&mut self.items, Vec::with_capacity(MAX_BATCH));
        send(&Response::Items { id: self.id, items });
        self.sent_any = true;
        self.last = Instant::now();
    }
}

/// The normalized form of a requested path (see [`paths::normalize`]), with
/// on-disk letter case on Windows.
pub fn resolve(path: &str, base: Option<&str>) -> Result<String, String> {
    let style = Style::native();
    let p = paths::normalize(path, base, &home_dir(), style)?;
    Ok(paths::fix_case(&p))
}

fn list(id: u64, path: &str, base: Option<&str>, cancel: &AtomicBool) {
    let dir = match resolve(path, base) {
        Ok(d) => d,
        Err(e) => {
            send(&Response::error(id, code::INVALID_PATH, e));
            return;
        }
    };
    // The parent of a normalized path only needs re-normalizing (its letter
    // case is already right), e.g. `\\server\share\` becomes `\\server\share`.
    let parent = parent_of(&dir).map(|p| paths::normalize(&p, None, &home_dir(), Style::native()).unwrap_or(p));
    // Tell the client where it really is before anything else.
    send(&Response::Location { id, path: dir.clone(), parent: parent.clone(), layout: None });

    #[cfg(windows)]
    {
        if dir.is_empty() {
            let mut b = Batcher::new(id);
            for (name, values) in roots::drives() {
                b.push(Entry { name, kind: Kind::Dir, hidden: false, link: false, values });
            }
            b.flush();
            send(&Response::Done { id, path: Some(String::new()), parent: None, name: None });
            return;
        }
    }

    // A server (`\\server`) is no folder: its shares are asked for instead.
    #[cfg(windows)]
    {
        if let Some(server) = paths::unc_server(&dir) {
            match windows::shares(server) {
                Ok(shares) => {
                    let mut b = Batcher::new(id);
                    for (name, hidden) in shares {
                        b.push(Entry { name, kind: Kind::Dir, hidden, link: false, values: Vec::new() });
                    }
                    b.flush();
                    send(&Response::Done { id, path: Some(dir), parent, name: None });
                }
                Err(e) => send(&error_response(id, &e)),
            }
            return;
        }
    }

    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => {
            send(&error_response(id, &e));
            return;
        }
    };
    let mut b = Batcher::new(id);
    for de in rd {
        if cancel.load(Ordering::Relaxed) {
            send(&Response::error(id, code::CANCELLED, "Cancelled"));
            return;
        }
        if let Ok(de) = de {
            b.push(entry_from(&de));
        }
    }
    b.flush();
    send(&Response::Done { id, path: Some(dir), parent, name: None });
}

fn entry_from(de: &fs::DirEntry) -> Entry {
    let name = de.file_name().to_string_lossy().into_owned();
    let ft = de.file_type().ok();
    let link = ft.is_some_and(|t| t.is_symlink());
    // For links, describe the target; fall back to the link itself if broken.
    let meta = if link { fs::metadata(de.path()).or_else(|_| de.metadata()) } else { de.metadata() };
    make_entry(name, link, meta, ft.is_some_and(|t| t.is_dir()))
}

/// The listing entry for one item, e.g. a folder just created.
fn entry_at(dir: &Path, name: &str) -> io::Result<Entry> {
    let path = dir.join(name);
    let own = fs::symlink_metadata(&path)?;
    let link = own.file_type().is_symlink();
    let meta = if link { fs::metadata(&path).or_else(|_| Ok(own.clone())) } else { Ok(own.clone()) };
    Ok(make_entry(name.to_owned(), link, meta, own.is_dir()))
}

/// `meta` describes the target for links; `dir_hint` is used if it failed.
fn make_entry(name: String, link: bool, meta: io::Result<fs::Metadata>, dir_hint: bool) -> Entry {
    let (kind, size, mtime, attr_hidden, attrs) = match &meta {
        Ok(m) => (
            if m.is_dir() { Kind::Dir } else { Kind::File },
            if m.is_dir() { 0 } else { m.len() },
            m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64),
            is_hidden_attr(m),
            Value::Text(attrs_text(m)),
        ),
        Err(_) => (if dir_hint { Kind::Dir } else { Kind::File }, 0, None, false, Value::Null),
    };
    // (What xcmd is still writing is hidden on Windows too.)
    let hidden = attr_hidden || (cfg!(unix) && name.starts_with('.')) || xcmd_core::folder_watch::is_working_file(&name);
    let size = if kind == Kind::Dir { Value::Null } else { Value::Int(size as i64) };
    let modified = mtime.map_or(Value::Null, Value::Int);
    Entry { name, kind, hidden, link, values: vec![size, modified, attrs] }
}

#[cfg(windows)]
fn is_hidden_attr(m: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden_attr(_: &fs::Metadata) -> bool {
    false
}

fn error_response(id: u64, e: &io::Error) -> Response {
    match e.kind() {
        io::ErrorKind::NotFound => Response::error(id, code::NOT_FOUND, "Folder not found"),
        io::ErrorKind::PermissionDenied => Response::error(id, code::ACCESS_DENIED, "Access denied"),
        _ => Response::Error { id, message: e.to_string(), code: None },
    }
}

fn details(id: u64, dir: &str, names: &[String], columns: &[String], cancel: &AtomicBool) {
    // The drives' Label, Size and Free.
    #[cfg(windows)]
    if dir.is_empty() {
        roots::drive_details(names, columns, |item| {
            if !cancel.load(Ordering::Relaxed) {
                send(&Response::Details { id, items: vec![item] });
            }
        });
        if cancel.load(Ordering::Relaxed) {
            send(&Response::error(id, code::CANCELLED, "Cancelled"));
        } else {
            send(&Response::Done { id, path: None, parent: None, name: None });
        }
        return;
    }
    let want_version = columns.iter().any(|f| f == "version");
    let mut items = Vec::new();
    let mut last = Instant::now();
    for name in names {
        if cancel.load(Ordering::Relaxed) {
            send(&Response::error(id, code::CANCELLED, "Cancelled"));
            return;
        }
        let path: PathBuf = Path::new(dir).join(name);
        let mut values = Vec::new();
        if want_version {
            // Always answer (null if there is no version), so the client
            // knows not to ask again.
            values.push(("version".to_owned(), file_version(&path).map_or(Value::Null, Value::Text)));
        }
        items.push(DetailItem { name: name.clone(), values });
        if items.len() >= 32 || last.elapsed() >= BATCH_INTERVAL {
            send(&Response::Details { id, items: std::mem::take(&mut items) });
            last = Instant::now();
        }
    }
    if !items.is_empty() {
        send(&Response::Details { id, items });
    }
    send(&Response::Done { id, path: None, parent: None, name: None });
}

/// An error of a `mkdir` or `rename`; `what` names the item for "no longer exists".
pub(crate) fn op_error(id: u64, e: &io::Error, what: &str) -> Response {
    match e.kind() {
        io::ErrorKind::NotFound => Response::error(id, code::NOT_FOUND, format!("“{what}” no longer exists")),
        io::ErrorKind::PermissionDenied => Response::error(id, code::ACCESS_DENIED, "Access denied"),
        io::ErrorKind::AlreadyExists => Response::error(id, code::EXISTS, format!("“{what}” already exists")),
        _ => Response::Error { id, message: e.to_string(), code: None },
    }
}

/// Answers a successful `mkdir`/`rename`: the item as it is now (so the
/// client can show it without re-reading the folder), then `done`.
pub(crate) fn send_created(id: u64, dir: &Path, name: &str) {
    if let Ok(e) = entry_at(dir, name) {
        send(&Response::Items { id, items: vec![e] });
    }
    send(&Response::Done { id, path: None, parent: None, name: Some(name.to_owned()) });
}

/// Creates folder `name` (possibly several levels) in `dir`.
fn mkdir(id: u64, dir: &str, name: &str) {
    let parts = match name_rules().components(name, std::path::MAIN_SEPARATOR_STR) {
        Ok(p) => p,
        Err(m) => return send(&Response::error(id, code::INVALID_NAME, m)),
    };
    let base = Path::new(dir);
    match fs::metadata(base) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return send(&Response::error(id, code::NOT_FOUND, format!("“{dir}” is not a folder"))),
        Err(e) => return send(&op_error(id, &e, dir)),
    }
    let target = parts.iter().fold(base.to_path_buf(), |p, n| p.join(n));
    if fs::symlink_metadata(&target).is_ok() {
        let shown = parts.join(std::path::MAIN_SEPARATOR_STR);
        return send(&Response::error(id, code::EXISTS, format!("“{shown}” already exists")));
    }
    // A file in the way of an intermediate level gives a vague OS error.
    let mut level = base.to_path_buf();
    for p in &parts[..parts.len() - 1] {
        level.push(p);
        if fs::metadata(&level).is_ok_and(|m| !m.is_dir()) {
            return send(&Response::error(id, code::EXISTS, format!("“{p}” is a file, not a folder")));
        }
    }
    if let Err(e) = fs::create_dir_all(&target) {
        return send(&op_error(id, &e, dir));
    }
    send_created(id, base, parts[0]);
}

/// Renames `name` in `dir` to `to`, never replacing another item. A change
/// of letter case only (`readme` → `README`) works on case-insensitive file
/// systems too.
fn rename(id: u64, dir: &str, name: &str, to: &str) {
    let base = Path::new(dir);
    match rename_in(base, name, to, &name_rules()) {
        Ok(()) => send_created(id, base, to),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => send(&Response::error(id, code::INVALID_NAME, e.to_string())),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            send(&Response::error(id, code::EXISTS, format!("“{to}” already exists")))
        }
        Err(e) => send(&op_error(id, &e, name)),
    }
}

/// Renames `name` to `to` in folder `base`, never replacing an item: an
/// `AlreadyExists` error if `to` is taken (by another item: a change of
/// letter case only works on a case-insensitive file system), and an
/// `InvalidInput` error (the rule broken) for a name the rules refuse.
pub(crate) fn rename_in(base: &Path, name: &str, to: &str, rules: &NameRules) -> io::Result<()> {
    rules.check(to).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
    let (src, dst) = (base.join(name), base.join(to));
    fs::symlink_metadata(&src)?;
    if name == to {
        return Ok(());
    }
    // `fs::rename` replaces an existing file, so look first. (Another
    // program could still create `to` in between; the window is tiny.)
    if fs::symlink_metadata(&dst).is_ok() && !(rules.same_name(name, to) && same_file(&src, &dst)) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("“{to}” already exists")));
    }
    fs::rename(&src, &dst)
}

/// Are two paths the same item (a case-insensitive file system finding
/// `README` for `readme`)? When unsure: no.
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(windows)]
mod windows {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalDrives() -> u32;
    }

    pub fn drives() -> Vec<String> {
        // SAFETY: GetLogicalDrives has no preconditions.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| format!("{}:\\", (b'A' + i) as char)).collect()
    }

    #[repr(C)]
    struct ShareInfo1 {
        name: *const u16,
        kind: u32,
        remark: *const u16,
    }

    #[link(name = "netapi32")]
    extern "system" {
        fn NetShareEnum(
            server: *const u16,
            level: u32,
            buf: *mut *mut u8,
            max_len: u32,
            read: *mut u32,
            total: *mut u32,
            resume: *mut u32,
        ) -> u32;
        fn NetApiBufferFree(buf: *mut u8) -> u32;
    }

    const MAX_PREFERRED_LENGTH: u32 = u32::MAX;
    const STYPE_MASK: u32 = 0xff;
    const STYPE_DISKTREE: u32 = 0;
    const STYPE_SPECIAL: u32 = 0x8000_0000;

    /// The folders a server (`\\server`) shares, each with whether it is
    /// hidden (administrative shares like `C$`, and any name ending in `$`).
    /// Printers and the like are left out.
    pub fn shares(server: &str) -> std::io::Result<Vec<(String, bool)>> {
        let wide: Vec<u16> = format!(r"\\{server}").encode_utf16().chain(Some(0)).collect();
        let mut buf: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        // SAFETY: `wide` is NUL-terminated; on success the API allocates
        // `buf`, which holds `read` SHARE_INFO_1 records and is freed below.
        let err = unsafe {
            NetShareEnum(wide.as_ptr(), 1, &mut buf, MAX_PREFERRED_LENGTH, &mut read, &mut total, std::ptr::null_mut())
        };
        if err != 0 {
            if !buf.is_null() {
                // SAFETY: allocated by NetShareEnum.
                unsafe { NetApiBufferFree(buf) };
            }
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        let mut out = Vec::with_capacity(read as usize);
        if !buf.is_null() {
            // SAFETY: as above; the records and their strings live until
            // the buffer is freed.
            unsafe {
                let infos = std::slice::from_raw_parts(buf as *const ShareInfo1, read as usize);
                for info in infos {
                    if info.kind & STYPE_MASK != STYPE_DISKTREE || info.name.is_null() {
                        continue;
                    }
                    let len = (0..).take_while(|&i| *info.name.add(i) != 0).count();
                    let name = String::from_utf16_lossy(std::slice::from_raw_parts(info.name, len));
                    let hidden = info.kind & STYPE_SPECIAL != 0 || name.ends_with('$');
                    out.push((name, hidden));
                }
                NetApiBufferFree(buf);
            }
        }
        Ok(out)
    }
}

// Its tests are Unix-only (Windows paths are tested in `paths`).
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn parents() {
        assert_eq!(parent_of("/"), None);
        assert_eq!(parent_of("/home"), Some("/".into()));
        assert_eq!(parent_of("/home/me/"), Some("/home".into()));
    }
}
