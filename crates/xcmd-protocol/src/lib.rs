//! Cross Commander plugin protocol.
//!
//! A plugin is an ordinary executable. Cross Commander starts it with piped
//! stdin/stdout and exchanges **one JSON object per line** (UTF-8, `\n`
//! terminated). Requests go to the plugin's stdin, responses come back on its
//! stdout; stderr is free for logging. Long operations stream several
//! responses for one request and finish with `done` or `error`. See
//! `README.md` for the full description.

pub mod container_range;
pub mod json;
pub mod manifest;
pub mod props;

pub use props::{group, mode_text, ModeChange, ModeOp, Principal, PropChange, PropDecl, PropItem, PropType, PropValue};

use json::{write_string, Json};
use std::collections::{BTreeMap, HashSet};

/// Version of the protocol described by this crate.
pub const PROTOCOL_VERSION: i64 = 1;

/// Machine-readable `code` values of `error` responses. Plugins may send
/// other codes; clients treat unknown codes like a missing one.
pub mod code {
    /// The client cancelled the request.
    pub const CANCELLED: &str = "cancelled";
    /// The path does not exist (any more).
    pub const NOT_FOUND: &str = "not_found";
    /// The plugin may not read the path.
    pub const ACCESS_DENIED: &str = "access_denied";
    /// The plugin does not implement the operation.
    pub const UNSUPPORTED: &str = "unsupported";
    /// The requested path is not a valid path (e.g. relative with no base).
    pub const INVALID_PATH: &str = "invalid_path";
    /// The item to create (or the new name) is already taken.
    pub const EXISTS: &str = "exists";
    /// The name is not allowed by the plugin (see [`NameRules`](super::NameRules)).
    pub const INVALID_NAME: &str = "invalid_name";
    /// `set_props`: the change needs rights the user doesn't have.
    pub const NOT_PERMITTED: &str = "not_permitted";
    /// `set_props`: a value the plugin refuses (bad date, unknown choice).
    pub const INVALID_VALUE: &str = "invalid_value";
}

/// Names of the optional operations a plugin can list in `hello`'s `ops`.
/// xcmd offers a command only when the plugin announces its operation.
pub mod op {
    /// Plugin-owned interactive PTYs, selected by `shell_context` during listing.
    pub const SHELL: &str = "shell";
    /// Read bytes of a file (`read`).
    pub const READ: &str = "read";
    /// Stage and conditionally commit file bytes (`write_*`).
    pub const WRITE: &str = "write";
    /// Stage a replacement conditional on the exact existing file bytes.
    pub const WRITE_COMPARE: &str = "write_compare";
    /// Rewrite a mounted container using streamed inputs and output.
    pub const CONTAINER_REWRITE: &str = "container_rewrite";
    /// `container_rewrite` takes `set_meta` changes (times, permissions,
    /// hidden of existing entries).
    pub const CONTAINER_META: &str = "container_meta";
    /// Remove a file only if its revision matches, and remove empty folders.
    pub const REMOVE_IF_REVISION: &str = "remove_if_revision";
    /// Create a folder (`mkdir`).
    pub const MKDIR: &str = "mkdir";
    /// Create symbolic links (`link`).
    pub const SYMLINK: &str = "symlink";
    /// Create hard links (`link` with `"hard":true`).
    pub const HARDLINK: &str = "hardlink";
    /// Rename an item within its folder (`rename`).
    pub const RENAME: &str = "rename";
    /// Rename many items of a folder, one after another (`renames`).
    pub const RENAMES: &str = "renames";
    /// Delete items permanently (`delete`).
    pub const DELETE: &str = "delete";
    /// Move items to the trash / Recycle Bin (`delete` with `"trash":true`).
    pub const TRASH: &str = "trash";
    /// Copy items to another folder of the same plugin (`copy`).
    pub const COPY: &str = "copy";
    /// Move items to another folder of the same plugin (`move`).
    pub const MOVE: &str = "move";
    /// List the places to start from, for xcmd's drive menu (`roots`).
    pub const ROOTS: &str = "roots";
    /// Keep the order the user gives the items of its top level, which it
    /// then lists in that order (`reorder`): saved connections, say.
    pub const REORDER: &str = "reorder";
    /// Add up the size of folders (`size`).
    pub const SIZE: &str = "size";
    /// With `size`, also report the totals of subfolders (`subsize`) when
    /// asked to (`"subfolders":true`).
    pub const SIZE_SUBFOLDERS: &str = "size_subfolders";
    /// Set modification times: honor `mtime` in `write_begin`, and
    /// `set_mtime` for existing items (folders, after their contents).
    pub const MTIME: &str = "mtime";
    /// Read the properties it declares in `hello` (`props`).
    pub const PROPS: &str = "props";
    /// Change editable properties (`set_props`, a long operation).
    pub const SET_PROPS: &str = "set_props";
    /// List users and groups for owner fields (`principals`).
    pub const PRINCIPALS: &str = "principals";
    /// Folders whose layout says `rows` can be viewed as tables (F3):
    /// `rows_open`, `rows_fetch`, `cell`.
    pub const ROWS: &str = "rows";
}

/// Which subfolder totals a `size` request asks for (`"subfolders":true`):
/// each subfolder at most `max_depth` levels below an asked folder, and
/// deeper ones of at least `min_bytes`; at most `max_reported` per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubSizes {
    pub max_depth: u32,
    pub min_bytes: u64,
    pub max_reported: u64,
}

impl Default for SubSizes {
    fn default() -> Self {
        SubSizes { max_depth: 2, min_bytes: 1024 * 1024, max_reported: 20_000 }
    }
}

impl SubSizes {
    /// Is a subfolder `depth` levels below an asked folder (1: directly in
    /// it), holding `bytes`, reported?
    pub fn wants(&self, depth: u32, bytes: u64) -> bool {
        depth >= 1 && (depth <= self.max_depth || bytes >= self.min_bytes)
    }
}

/// Compression levels of a new or edited container (`options.level` of
/// `container_begin`, and `levels` of `container.create`). Each provider
/// maps them to its own method and settings.
pub mod level {
    /// No compression.
    pub const STORE: &str = "store";
    pub const FAST: &str = "fast";
    /// The default.
    pub const NORMAL: &str = "normal";
    pub const BEST: &str = "best";
}

/// Maximum bytes requested in a single `read`.
pub const MAX_READ_BYTES: u64 = 1024 * 1024;
/// Maximum decoded bytes in a single `write_chunk`.
pub const MAX_WRITE_BYTES: u64 = 1024 * 1024;

/// Kinds of [`Root`]: what a place is. (xcmd shows every place as a
/// folder; the kind is for later uses, such as ejecting a USB stick.)
pub mod root {
    /// A fixed disk, or a volume on one.
    pub const DRIVE: &str = "drive";
    /// A USB stick, a memory card…
    pub const REMOVABLE: &str = "removable";
    /// A network share or drive; from a plugin that isn't `local`, a server
    /// (a saved connection).
    pub const NETWORK: &str = "network";
    /// A CD, DVD or Blu-ray drive.
    pub const OPTICAL: &str = "optical";
    /// The user's home folder.
    pub const HOME: &str = "home";
    /// The top of the file system (`/`).
    pub const ROOT: &str = "root";
    /// Any other folder worth starting from.
    pub const FOLDER: &str = "folder";
    /// An account or a set of credentials (an AWS profile).
    pub const PROFILE: &str = "profile";
}

/// Icons a plugin can give the items of a folder (`icon` of a layout,
/// `root_item_icon`): database objects, as SQL Server Management Studio
/// draws them. Unknown icons are drawn as usual.
pub mod item_icon {
    pub const SERVER: &str = "server";
    pub const DATABASE: &str = "database";
    pub const TABLE: &str = "table";
    pub const VIEW: &str = "view";
    pub const PROCEDURE: &str = "procedure";
    pub const FUNCTION: &str = "function";
    pub const SYNONYM: &str = "synonym";
    pub const TYPE: &str = "type";
    pub const SCHEMA: &str = "schema";
    pub const USER: &str = "user";
    pub const COLUMN: &str = "column";
    pub const KEY: &str = "key";
    pub const INDEX: &str = "index";
    pub const CONSTRAINT: &str = "constraint";
    pub const TRIGGER: &str = "trigger";
    /// A phone or tablet (in the same style).
    pub const PHONE: &str = "phone";
}

/// Icons for a plugin's root heading and root tab.
pub mod root_icon {
    /// This computer: the local plugin's drives and places.
    pub const COMPUTER: &str = "computer";
    pub const DRIVE: &str = "drive";
    pub const BUCKET: &str = "bucket";
    pub const TERMINAL: &str = "terminal";
    pub const DATABASE: &str = "database";
    /// Servers on the internet (FTP, WebDAV).
    pub const GLOBE: &str = "globe";
    /// Shared folders on a network (SMB).
    pub const NETWORK: &str = "network";
    /// Phones and tablets (Android).
    pub const PHONE: &str = "phone";
    /// Cloud drives (OneDrive, Dropbox).
    pub const CLOUD: &str = "cloud";
}

/// A place to start from, as the drive menu shows it: a drive, the home
/// folder, a mounted volume…
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// What to `list`, in the plugin's form (e.g. `C:\`).
    pub path: String,
    /// The short name shown first, e.g. `C:` or `Home`.
    pub name: String,
    /// More about it, shown after the name: a volume label (`Windows`),
    /// `Network`…
    pub label: Option<String>,
    /// What it is (see [`root`]).
    pub kind: Option<String>,
}

impl Root {
    pub fn new(path: impl Into<String>, name: impl Into<String>, kind: &str) -> Root {
        Root { path: path.into(), name: name.into(), label: None, kind: Some(kind.to_owned()) }
    }

    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("path", &self.path);
        o.str("name", &self.name);
        if let Some(l) = &self.label {
            o.str("label", l);
        }
        if let Some(k) = &self.kind {
            o.str("kind", k);
        }
        *out = o.finish();
    }

    fn from_json(v: &Json) -> Option<Root> {
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        let path = s("path")?;
        Some(Root { name: s("name").unwrap_or_else(|| path.clone()), path, label: s("label"), kind: s("kind") })
    }
}

/// Something a plugin offers to do from its node in the drive menu, as
/// `roots` lists it: `{"id":"new","title":"New connection…"}`. Choosing it
/// sends `root_action` with its `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootAction {
    /// What the plugin knows it by.
    pub id: String,
    /// What the menu shows (end it with … if it asks for more).
    pub title: String,
}

impl RootAction {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        RootAction { id: id.into(), title: title.into() }
    }

    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("id", &self.id);
        o.str("title", &self.title);
        *out = o.finish();
    }

    fn from_json(v: &Json) -> Option<RootAction> {
        let id = v.get("id")?.as_str()?.to_owned();
        let title = v.get("title").and_then(Json::as_str).map_or_else(|| id.clone(), str::to_owned);
        Some(RootAction { id, title })
    }
}

/// Kinds of `ask` a plugin can send during a long operation. xcmd shows
/// unknown kinds with the plugin's message and choices as they are.
pub mod ask {
    /// An item could not be processed (in use, access denied…).
    /// Choices: `retry`, `skip`.
    pub const ERROR: &str = "error";
    /// A read-only item is about to be deleted. Choices: `delete`, `skip`.
    pub const READONLY: &str = "readonly";
    /// The item's volume has no trash; deleting would be permanent.
    /// Choices: `delete`, `skip`.
    pub const NO_TRASH: &str = "no_trash";
    /// The destination already has an item of that name. The `ask` carries
    /// both items' details (`src`, `dst`). Choices: `overwrite`,
    /// `overwrite_older`, `skip`; where the item can't be replaced (a file
    /// and a folder), `keep_both` (copy under a new name) and `skip`.
    pub const EXISTS: &str = "exists";

    /// The question about item `name` (`src`), of which there is one already
    /// (`dst`; None if nothing is known about it), and its choices. A file
    /// and a folder can't replace each other, only be skipped.
    pub fn exists(name: &str, src: super::ItemInfo, dst: Option<super::ItemInfo>) -> (String, Vec<super::Choice>) {
        let skip = super::Choice::new("skip", "Skip");
        if kinds_differ(src, dst) {
            let what = if src.is_dir { "file" } else { "folder" };
            return (format!("The destination has a {what} named “{name}”, so it can't be replaced."), vec![skip]);
        }
        let overwrite = super::Choice::new("overwrite", "Overwrite");
        let older = super::Choice::new("overwrite_older", "Overwrite if older");
        (format!("“{name}” already exists in the destination."), vec![overwrite, older, skip])
    }

    /// Whether `src` replaces `dst` with answer `choice` to [`exists`] (or to
    /// an earlier one, given for the rest).
    pub fn replaces(choice: &str, src: super::ItemInfo, dst: Option<super::ItemInfo>) -> bool {
        match choice {
            _ if kinds_differ(src, dst) => false,
            "overwrite" => true,
            "overwrite_older" => matches!((dst.and_then(|dst| dst.modified), src.modified), (Some(dst), Some(src)) if dst < src),
            _ => false,
        }
    }

    /// (Two folders don't come here: they are merged.)
    fn kinds_differ(src: super::ItemInfo, dst: Option<super::ItemInfo>) -> bool {
        src.is_dir || dst.is_some_and(|dst| dst.is_dir)
    }

    /// The choice Enter takes, by its place in `choices`. A name clash goes
    /// on with what was asked for: `overwrite`. Every other question is about
    /// something the user hasn't agreed to, so it takes `skip`. None if the
    /// plugin offers neither.
    pub fn default_choice(kind: &str, choices: &[super::Choice]) -> Option<usize> {
        let at = |key: &str| choices.iter().position(|c| c.key == key);
        (kind == EXISTS).then(|| at("overwrite")).flatten().or_else(|| at("skip"))
    }
}

/// How much of a committed write a plugin has sent on to its server, for
/// plugins that stage writes and upload at the commit.
#[derive(Debug)]
pub struct UploadProgress {
    id: u64,
    total: u64,
    /// The bytes last told, and when.
    last: std::sync::Mutex<(u64, Option<std::time::Instant>)>,
}

impl UploadProgress {
    /// Of request `id`, a file of `total` bytes.
    pub fn new(id: u64, total: u64) -> Self {
        UploadProgress { id, total, last: std::sync::Mutex::new((0, None)) }
    }

    /// `bytes` are sent: what to tell xcmd, if it is time to (five times a
    /// second at most, and never less than before, as when it is sent again).
    pub fn sent(&self, bytes: u64) -> Option<Response> {
        let mut last = self.last.lock().ok()?;
        if bytes <= last.0 || last.1.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(200)) {
            return None;
        }
        *last = (bytes, Some(std::time::Instant::now()));
        Some(Response::Progress {
            id: self.id,
            done: 0,
            total: None,
            bytes,
            total_bytes: Some(self.total),
            current: None,
            skipped: 0,
            waiting: None,
        })
    }
}

/// Size and date of an item, in an `ask` (e.g. both sides of a name clash).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ItemInfo {
    pub is_dir: bool,
    /// Bytes (files).
    pub size: Option<u64>,
    /// Seconds since the Unix epoch.
    pub modified: Option<i64>,
}

impl ItemInfo {
    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("k", if self.is_dir { "d" } else { "f" });
        if let Some(s) = self.size {
            o.int("size", s as i64);
        }
        if let Some(m) = self.modified {
            o.int("modified", m);
        }
        *out = o.finish();
    }

    fn from_json(v: Option<&Json>) -> Option<ItemInfo> {
        let v = v?;
        v.as_object()?;
        Some(ItemInfo {
            is_dir: v.get("k").and_then(Json::as_str) == Some("d"),
            size: v.get("size").and_then(Json::as_u64),
            modified: v.get("modified").and_then(Json::as_i64),
        })
    }
}

/// One answer an `ask` offers. Stopping the whole operation is always
/// possible (with `cancel`), so it is not among the choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What is sent back in `answer`, e.g. `skip`.
    pub key: String,
    /// Button text, e.g. "Skip".
    pub label: String,
}

impl Choice {
    pub fn new(key: &str, label: &str) -> Self {
        Choice { key: key.into(), label: label.into() }
    }
}

/// A form's `sections` (none if absent).
fn parse_sections(v: Option<&Json>) -> Result<Vec<FormSection>, &'static str> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let mut keys = HashSet::new();
    v.as_array().ok_or("invalid \"sections\"")?.iter().map(|section| {
        section.as_object().ok_or("invalid form section")?;
        let key = section.get("key").and_then(Json::as_str).filter(|s| !s.is_empty()).ok_or("invalid section key")?;
        if !keys.insert(key.to_owned()) { return Err("duplicate section key"); }
        let label = section.get("label").and_then(Json::as_str).ok_or("invalid section label")?;
        let text = |name| match section.get(name) {
            None => Ok(String::new()),
            Some(v) => v.as_str().map(str::to_owned).ok_or("invalid section text"),
        };
        let open = match section.get("open") {
            None => false,
            Some(v) => v.as_bool().ok_or("invalid section flag")?,
        };
        Ok(FormSection { key: key.into(), label: label.into(), open, summary: text("summary")?, empty: text("empty")? })
    }).collect()
}

/// A form field's `suggestions` (none if absent).
fn parse_suggestions(v: Option<&Json>) -> Result<Vec<Suggestion>, &'static str> {
    let Some(v) = v else { return Ok(Vec::new()) };
    v.as_array().ok_or("invalid field suggestions")?.iter().map(|suggestion| {
        let label = suggestion.get("label").and_then(Json::as_str).ok_or("invalid suggestion label")?;
        let values = suggestion.get("values").and_then(Json::as_object).ok_or("invalid suggestion values")?;
        let values = values.iter()
            .map(|(k, v)| Ok((k.to_owned(), v.as_str().ok_or("invalid suggestion value")?.to_owned())))
            .collect::<Result<_, &str>>()?;
        Ok(Suggestion { label: label.into(), values })
    }).collect()
}

/// One editable field in a plugin form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormField {
    pub key: String,
    pub label: String,
    pub value: String,
    pub secret: bool,
    pub required: bool,
    /// The [`FormSection`] it is in, by its key. Then it can't be
    /// `required`: it may be out of sight.
    pub section: Option<String>,
    /// Values to pick from; anything else can still be typed.
    pub suggestions: Vec<Suggestion>,
}

/// Something to pick for a [`FormField`]: it fills in the form's fields
/// it has `values` for (by key).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub values: BTreeMap<String, String>,
}

impl Suggestion {
    pub fn fill(&self, fields: &mut [FormField]) {
        for field in fields {
            if let Some(value) = self.values.get(&field.key) {
                field.value.clone_from(value);
            }
        }
    }
}

/// Fields of a plugin form shown under a line that opens and closes them,
/// after the fields that are in no section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormSection {
    pub key: String,
    pub label: String,
    /// Shown open at first.
    pub open: bool,
    /// What is set there, on its line: text with fields' keys in braces
    /// (`{user}@{host}`).
    pub summary: String,
    /// Its line's text instead while a field `summary` names is empty.
    pub empty: String,
}

impl FormSection {
    /// [`FormSection::summary`] with the values `fields` have now.
    pub fn summary_of(&self, fields: &[FormField]) -> String {
        let mut out = String::new();
        let mut rest = self.summary.as_str();
        while let Some((before, key, after)) = placeholder(rest) {
            out.push_str(before);
            let value = fields.iter().find(|f| f.key == key && !f.secret).map_or("", |f| f.value.trim());
            if value.is_empty() {
                return self.empty.clone();
            }
            out.push_str(value);
            rest = after;
        }
        out + rest
    }
}

/// The first `{key}` in `text`, with what is before and after it.
fn placeholder(text: &str) -> Option<(&str, &str, &str)> {
    let (before, rest) = text.split_once('{')?;
    let (key, after) = rest.split_once('}')?;
    Some((before, key, after))
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Dir,
}

/// A column value as sent by a plugin. Numbers carry sizes (bytes), times
/// (seconds since the Unix epoch) and counts; the app formats them.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Value::Int(i) => Some(i),
            Value::Float(f) if f.fract() == 0.0 => Some(f as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Value::Int(i) => Some(i as f64),
            Value::Float(f) => Some(f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn from_json(v: &Json) -> Value {
        match v {
            Json::Int(i) => Value::Int(*i),
            Json::Float(f) => Value::Float(*f),
            Json::Str(s) => Value::Text(s.clone()),
            Json::Bool(b) => Value::Int(i64::from(*b)),
            _ => Value::Null,
        }
    }

    pub fn write_json(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Int(i) => out.push_str(&i.to_string()),
            Value::Float(f) => Json::Float(*f).write_to(out),
            Value::Text(s) => write_string(out, s),
        }
    }
}

/// One item of a directory listing.
///
/// Only what the app itself needs is a fixed field (name, folder or file,
/// hidden, link). Everything shown in columns is in `values`, one per
/// *inline* column of [`PluginInfo::columns`], in their declared order.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Full name (with extension); the item's identity within its folder.
    pub name: String,
    pub kind: Kind,
    pub hidden: bool,
    /// The item is a symbolic link (or junction); `kind` describes the target.
    pub link: bool,
    /// Values of the inline columns, positionally (missing ones are null).
    pub values: Vec<Value>,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    /// Value of inline column number `i` (null if absent).
    pub fn value(&self, i: usize) -> &Value {
        static NULL: Value = Value::Null;
        self.values.get(i).unwrap_or(&NULL)
    }

    /// Writes the compact wire form: `{"n":..,"k":"d"|"f","v":[..],"h":true,"l":true}`.
    /// Optional members are omitted when they have their default value.
    pub fn write_json(&self, out: &mut String) {
        out.push_str("{\"n\":");
        write_string(out, &self.name);
        out.push_str(if self.is_dir() { ",\"k\":\"d\"" } else { ",\"k\":\"f\"" });
        // Trailing nulls need not be sent.
        let used = self.values.iter().rposition(|v| !v.is_null()).map_or(0, |i| i + 1);
        if used > 0 {
            out.push_str(",\"v\":[");
            for (i, v) in self.values[..used].iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                v.write_json(out);
            }
            out.push(']');
        }
        if self.hidden {
            out.push_str(",\"h\":true");
        }
        if self.link {
            out.push_str(",\"l\":true");
        }
        out.push('}');
    }

    pub fn from_json(v: &Json) -> Option<Entry> {
        Some(Entry {
            name: v.get("n")?.as_str()?.to_owned(),
            kind: match v.get("k").and_then(Json::as_str) {
                Some("d") => Kind::Dir,
                _ => Kind::File,
            },
            hidden: v.get("h").and_then(Json::as_bool).unwrap_or(false),
            link: v.get("l").and_then(Json::as_bool).unwrap_or(false),
            values: v.get("v").and_then(Json::as_array).unwrap_or_default().iter().map(Value::from_json).collect(),
        })
    }
}

/// What a column holds, which decides how the app formats, aligns, sorts and
/// totals it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnType {
    /// The item's name. Derived by the app from `Entry::name` (no value sent);
    /// shown without the extension when an `Ext` column is visible.
    Name,
    /// The extension, derived by the app from the name (no value sent).
    Ext,
    Text,
    Number,
    /// Bytes; shown as "1.2 MB", summed in the panel footer.
    Size,
    /// Seconds since the Unix epoch; shown in local time.
    DateTime,
    /// Text compared part by part ("1.10" > "1.9").
    Version,
}

impl ColumnType {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnType::Name => "name",
            ColumnType::Ext => "ext",
            ColumnType::Text => "text",
            ColumnType::Number => "number",
            ColumnType::Size => "size",
            ColumnType::DateTime => "datetime",
            ColumnType::Version => "version",
        }
    }

    /// Unknown types are shown as text.
    pub fn parse(s: &str) -> ColumnType {
        match s {
            "name" => ColumnType::Name,
            "ext" => ColumnType::Ext,
            "number" => ColumnType::Number,
            "size" => ColumnType::Size,
            "datetime" => ColumnType::DateTime,
            "version" => ColumnType::Version,
            _ => ColumnType::Text,
        }
    }

    /// Values computed by the app rather than sent by the plugin.
    pub fn is_derived(self) -> bool {
        matches!(self, ColumnType::Name | ColumnType::Ext)
    }

    pub fn right_aligned(self) -> bool {
        matches!(self, ColumnType::Number | ColumnType::Size)
    }
}

/// A column, declared by the plugin in `hello`. The app knows columns only
/// by `key` and `kind`; the user's column settings refer to `key`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub key: String,
    pub label: String,
    pub kind: ColumnType,
    /// Preferred width in points (the name column takes the remaining space).
    pub width: Option<f32>,
    /// Shown by default (the user can show or hide it).
    pub visible: bool,
    pub sortable: bool,
    /// Expensive: not in `list` items, fetched with `details` for visible rows.
    pub lazy: bool,
    /// For lazy columns: lower-case file extensions it applies to; empty = all files.
    pub exts: Vec<String>,
    /// For lazy columns: folders have it too (asked for with `details`, as
    /// files are). `exts` is for files only.
    pub folders: bool,
}

impl ColumnDef {
    pub fn new(key: &str, label: &str, kind: ColumnType) -> Self {
        ColumnDef {
            key: key.into(),
            label: label.into(),
            kind,
            width: None,
            visible: true,
            sortable: true,
            lazy: false,
            exts: Vec::new(),
            folders: false,
        }
    }

    /// Sent with every item (in `Entry::values`).
    pub fn is_inline(&self) -> bool {
        !self.lazy && !self.kind.is_derived()
    }

    /// For lazy columns: does the column apply to this item: a folder if
    /// it says so, a file by its extension.
    pub fn applies_to_item(&self, name: &str, is_dir: bool) -> bool {
        if is_dir { self.folders } else { self.applies_to(name) }
    }

    /// For lazy columns: does the column apply to this file name?
    pub fn applies_to(&self, file_name: &str) -> bool {
        if self.exts.is_empty() {
            return true;
        }
        match file_name.rfind('.') {
            Some(i) if i > 0 => {
                let ext = &file_name[i + 1..];
                self.exts.iter().any(|e| e.eq_ignore_ascii_case(ext))
            }
            _ => false,
        }
    }

    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("key", &self.key);
        o.str("label", &self.label);
        o.str("type", self.kind.as_str());
        if let Some(w) = self.width {
            o.raw("width", &Json::Float(w as f64).to_string());
        }
        if !self.visible {
            o.raw("visible", "false");
        }
        if !self.sortable {
            o.raw("sortable", "false");
        }
        if self.lazy {
            o.raw("lazy", "true");
        }
        if !self.exts.is_empty() {
            o.str_array("exts", &self.exts);
        }
        if self.folders {
            o.raw("folders", "true");
        }
        *out = o.finish();
    }

    fn from_json(f: &Json) -> Option<ColumnDef> {
        let key = f.get("key")?.as_str()?.to_owned();
        let label = f.get("label").and_then(Json::as_str).unwrap_or(&key).to_owned();
        let flag = |k: &str, default: bool| f.get(k).and_then(Json::as_bool).unwrap_or(default);
        Some(ColumnDef {
            kind: ColumnType::parse(f.get("type").and_then(Json::as_str).unwrap_or("text")),
            width: f.get("width").and_then(|w| match w {
                Json::Int(i) => Some(*i as f32),
                Json::Float(x) => Some(*x as f32),
                _ => None,
            }),
            visible: flag("visible", true),
            sortable: flag("sortable", true),
            lazy: flag("lazy", false),
            exts: str_array(f.get("exts")),
            folders: flag("folders", false),
            key,
            label,
        })
    }
}

/// Which names a plugin accepts for new folders and renamed items, declared
/// in `hello` (`names`). xcmd checks names against these while the user
/// types, so mistakes show up at once; the plugin still has the last word
/// when the request arrives (and uses the same check).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRules {
    /// Characters that may not appear in a name. Control characters
    /// (U+0000–U+001F, U+007F) are never allowed.
    pub forbidden: String,
    /// Names that are reserved, with or without an extension (`CON`,
    /// `con.txt`), always compared ignoring case.
    pub reserved: Vec<String>,
    /// Characters a name may not end with (`". "` on Windows).
    pub no_trailing: String,
    /// Longest allowed name, in characters.
    pub max_len: Option<usize>,
    /// `false`: `a.txt` and `A.TXT` are the same item.
    pub case_sensitive: bool,
}

impl NameRules {
    /// What is assumed when a plugin declares nothing: anything but the
    /// separator (and control characters), case-sensitive.
    pub fn basic(sep: &str) -> Self {
        NameRules {
            forbidden: sep.to_owned(),
            reserved: Vec::new(),
            no_trailing: String::new(),
            max_len: None,
            case_sensitive: true,
        }
    }

    /// Checks one name (no separators). The error is a sentence for the user.
    pub fn check(&self, name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("Type a name".into());
        }
        if name == "." || name == ".." {
            return Err(format!("“{name}” can't be used as a name"));
        }
        if name.chars().any(|c| c.is_control()) {
            return Err("Names can't contain control characters".into());
        }
        if name.chars().any(|c| self.forbidden.contains(c)) {
            let list: Vec<String> = self.forbidden.chars().map(String::from).collect();
            return Err(if list.len() == 1 {
                format!("Names can't contain {}", list[0])
            } else {
                format!("Names can't contain any of {}", list.join(" "))
            });
        }
        if name.chars().last().is_some_and(|c| self.no_trailing.contains(c)) {
            let what = |c: char| match c {
                '.' => "a dot".to_owned(),
                ' ' => "a space".to_owned(),
                c => format!("“{c}”"),
            };
            let all: Vec<String> = self.no_trailing.chars().map(what).collect();
            return Err(format!("Names can't end with {}", all.join(" or ")));
        }
        // `CON`, `con.txt`, `Con .log`: the part before the first dot, without
        // trailing spaces, is what Windows checks.
        let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
        if let Some(r) = self.reserved.iter().find(|r| r.eq_ignore_ascii_case(stem)) {
            return Err(format!("“{r}” is a reserved name"));
        }
        if let Some(max) = self.max_len {
            if name.chars().count() > max {
                return Err(format!("Names can be at most {max} characters long"));
            }
        }
        Ok(())
    }

    /// Splits a name for `mkdir` into folder names: by the plugin's separator
    /// and by `/`, ignoring empty parts (`a//b/` is `a`, `b`), and checks
    /// each one.
    pub fn components<'a>(&self, name: &'a str, sep: &str) -> Result<Vec<&'a str>, String> {
        let parts: Vec<&str> =
            name.split(|c: char| c == '/' || sep.contains(c)).filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return Err("Type a name".into());
        }
        for p in &parts {
            self.check(p)?;
        }
        Ok(parts)
    }

    /// Do two names refer to the same item under these rules?
    pub fn same_name(&self, a: &str, b: &str) -> bool {
        if self.case_sensitive {
            a == b
        } else {
            a == b || a.to_lowercase() == b.to_lowercase()
        }
    }

    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("forbidden", &self.forbidden);
        if !self.reserved.is_empty() {
            o.str_array("reserved", &self.reserved);
        }
        if !self.no_trailing.is_empty() {
            o.str("no_trailing", &self.no_trailing);
        }
        if let Some(m) = self.max_len {
            o.int("max_len", m as i64);
        }
        o.raw("case_sensitive", if self.case_sensitive { "true" } else { "false" });
        *out = o.finish();
    }

    fn from_json(v: Option<&Json>, sep: &str) -> NameRules {
        let basic = NameRules::basic(sep);
        let Some(v) = v.filter(|v| v.as_object().is_some()) else { return basic };
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        NameRules {
            forbidden: s("forbidden").unwrap_or(basic.forbidden),
            reserved: str_array(v.get("reserved")),
            no_trailing: s("no_trailing").unwrap_or_default(),
            max_len: v.get("max_len").and_then(Json::as_u64).map(|m| m as usize),
            case_sensitive: v.get("case_sensitive").and_then(Json::as_bool).unwrap_or(true),
        }
    }
}

/// Maximum number of leading file bytes inspected for container identification.
pub const MAX_CONTAINER_PROBE_BYTES: usize = 4096;

/// A hexadecimal byte sequence at a fixed offset from the start of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSignature {
    pub offset: u16,
    pub bytes: String,
}

/// Rules identifying files a container provider can mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRules {
    /// Case-insensitive extensions without the leading dot.
    pub extensions: Vec<String>,
    /// Alternative hexadecimal byte sequences at specified offsets.
    pub signatures: Vec<ContainerSignature>,
    /// Present when the provider can also create new containers.
    pub create: Option<ContainerCreate>,
}

/// What a provider creates (`container.create` in `hello`): started with an
/// empty snapshot, it treats it as an empty container of its format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerCreate {
    /// Extensions it creates, without the leading dot (`zip`, `tar.gz`).
    pub extensions: Vec<String>,
    /// The [`level`]s it accepts in `options`; empty: none (no compression).
    pub levels: Vec<String>,
    /// Those of `extensions` that hold exactly one file (`gz`, `xz`).
    pub one_file: Vec<String>,
}

impl ContainerCreate {
    /// The longest advertised extension `name` ends with (after a dot and a
    /// nonempty stem), compared ignoring case.
    pub fn extension_of<'a>(&'a self, name: &str) -> Option<&'a str> {
        self.extensions
            .iter()
            .filter(|ext| {
                let ext_len = ext.len() + 1;
                name.len() > ext_len
                    && name.is_char_boundary(name.len() - ext_len)
                    && name[name.len() - ext_len..].strip_prefix('.')
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            })
            .max_by_key(|ext| ext.len())
            .map(String::as_str)
    }
}

impl ContainerRules {
    /// Reads rules in the protocol's form: `extensions` and `signatures` of
    /// `matching` (a `hello`'s `container`, or a manifest's `match`), and
    /// `create` (inside `container`, or beside `match` in a manifest).
    pub fn from_json(matching: &Json, create: Option<&Json>) -> Result<ContainerRules, String> {
        Ok(ContainerRules {
            extensions: str_array(matching.get("extensions")),
            signatures: match matching.get("signatures") {
                None => Vec::new(),
                Some(signatures) => signatures.as_array()
                    .ok_or("invalid container signatures")?
                    .iter()
                    .map(|signature| {
                        let offset = match signature.get("offset") {
                            None => 0,
                            Some(offset) => offset.as_u64()
                                .and_then(|value| u16::try_from(value).ok())
                                .ok_or("invalid container signature offset")?,
                        };
                        let bytes = signature.get("bytes").and_then(Json::as_str)
                            .ok_or("invalid container signature bytes")?.to_owned();
                        Ok(ContainerSignature { offset, bytes })
                    })
                    .collect::<Result<Vec<_>, &str>>()?,
            },
            create: match create {
                None => None,
                Some(create) if create.as_object().is_some() => Some(ContainerCreate {
                    extensions: str_array(create.get("extensions")),
                    levels: str_array(create.get("levels")),
                    one_file: str_array(create.get("one_file")),
                }),
                Some(_) => return Err("invalid container create".into()),
            },
        })
    }

    /// Writes `extensions` and `signatures` (a manifest's `match`, or a
    /// `hello`'s `container` without `create`).
    pub fn write_match(&self) -> String {
        let mut rules = ObjWriter::new(String::new());
        rules.str_array("extensions", &self.extensions);
        if !self.signatures.is_empty() {
            let out = rules.key("signatures");
            out.push('[');
            for (i, signature) in self.signatures.iter().enumerate() {
                if i > 0 { out.push(','); }
                let mut item = ObjWriter::new(String::new());
                if signature.offset != 0 {
                    item.int("offset", i64::from(signature.offset));
                }
                item.str("bytes", &signature.bytes);
                out.push_str(&item.finish());
            }
            out.push(']');
        }
        rules.finish()
    }

    /// Writes `create`, if the provider creates containers.
    pub fn write_create(&self) -> Option<String> {
        let create = self.create.as_ref()?;
        let mut item = ObjWriter::new(String::new());
        item.str_array("extensions", &create.extensions);
        item.str_array("levels", &create.levels);
        if !create.one_file.is_empty() {
            item.str_array("one_file", &create.one_file);
        }
        Some(item.finish())
    }

    /// Returns whether these rules can be checked within the probe limit.
    pub fn is_valid(&self) -> bool {
        let valid_hex = |hex: &str| {
            !hex.is_empty() && hex.len().is_multiple_of(2)
                && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        };
        (!self.extensions.is_empty() || !self.signatures.is_empty())
            && self.extensions.iter().all(|extension| {
                !extension.is_empty() && !extension.contains('.')
            })
            && self.signatures.iter().all(|signature| {
                valid_hex(&signature.bytes)
                    && usize::from(signature.offset).checked_add(signature.bytes.len() / 2)
                        .is_some_and(|end| end <= MAX_CONTAINER_PROBE_BYTES)
            })
    }

    /// Returns whether a filename has an advertised extension.
    pub fn matches_name(&self, name: &str) -> bool {
        name.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && self.extensions.iter().any(|candidate| candidate.eq_ignore_ascii_case(ext))
        })
    }

    /// Returns whether any advertised signature matches the leading file bytes.
    pub fn matches_content(&self, bytes: &[u8]) -> bool {
        self.signatures.iter().any(|signature| {
            let offset = usize::from(signature.offset);
            let hex = &signature.bytes;
            !hex.is_empty() && hex.len().is_multiple_of(2)
                && offset.checked_add(hex.len() / 2)
                    .and_then(|end| bytes.get(offset..end))
                    .is_some_and(|bytes| {
                        hex.as_bytes().as_chunks::<2>().0.iter().zip(bytes).all(|(&[hi, lo], byte)| {
                            let digit = |c: u8| (c as char).to_digit(16);
                            digit(hi).zip(digit(lo))
                                .is_some_and(|(hi, lo)| (hi * 16 + lo) == u32::from(*byte))
                        })
                    })
        })
    }
}

/// What a plugin tells about itself in reply to `hello`.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginInfo {
    pub name: String,
    /// The plugin's own version (`"1.4.2"`), if it says.
    pub version: Option<String>,
    pub protocol: i64,
    /// Path separator used by the plugin's paths (`/` or `\`).
    pub sep: String,
    /// Initial path to show.
    pub home: String,
    /// Name and icon for the plugin's empty root, if it has one.
    pub root_name: Option<String>,
    pub root_icon: Option<String>,
    /// The columns, in display order.
    pub columns: Vec<ColumnDef>,
    /// The columns of its top level (`""`: saved connections, profiles,
    /// drives), if they aren't `columns` (empty: they are). Their values are
    /// sent with the top level's items as `columns`' are with a folder's.
    pub root_columns: Vec<ColumnDef>,
    /// Other sets of columns, for folders whose `location` names them
    /// (a database's tables, a table's columns), in declared order.
    pub layouts: Vec<Layout>,
    /// How the top level's items are drawn (see [`item_icon`]).
    pub root_item_icon: Option<String>,
    /// Optional operations the plugin implements (see [`op`]); empty for a
    /// read-only plugin.
    pub ops: Vec<String>,
    /// Names the plugin accepts for new and renamed items.
    pub names: NameRules,
    /// Its paths are paths in this computer's file system (`"local":true`),
    /// so xcmd can open its files with the system's apps and hand its items
    /// to other programs.
    pub local: bool,
    /// Present when the plugin can mount files as containers.
    pub container: Option<ContainerRules>,
    /// The properties it can tell about items (with `props`), in display order.
    pub props: Vec<PropDecl>,
    /// The package and contribution it is (`archives`, `zip`), so a loose
    /// executable says what it overrides; None from plugins that don't say.
    pub package: Option<String>,
    pub contribution: Option<String>,
    /// The roles it serves (see [`manifest::role`]); empty: read as
    /// [`PluginInfo::roles_or_default`] says.
    pub roles: Vec<String>,
    /// Static actions, run with `root_action` (see [`RootAction`]), that xcmd
    /// can offer before asking for `roots`.
    pub actions: Vec<RootAction>,
}

/// A set of columns a plugin declares for some of its folders (`layouts`
/// in `hello`); a folder uses it when its `location` names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// What `location` names it by, and the user's settings are kept under.
    pub key: String,
    /// What menus call it (`key` if the plugin gives none).
    pub label: String,
    pub columns: Vec<ColumnDef>,
    /// Its folders' folders can be viewed as tables (`rows_open`): a
    /// database's tables (with [`op::ROWS`]).
    pub rows: bool,
    /// How its folders' items are drawn (see [`item_icon`]); None: as
    /// files and folders are.
    pub icon: Option<String>,
    /// How its folders themselves are drawn (a table's folder: `table`), for
    /// a tab on one whose parent wasn't listed; None: as groups of objects,
    /// if any layout has an `icon`, else as folders are.
    pub folder_icon: Option<String>,
    /// Its folders' items come in an order of the plugin's (a database's
    /// kinds of objects): shown in it, with no column sorted, until the
    /// user sorts them.
    pub ordered: bool,
}

impl Layout {
    fn from_json(v: &Json) -> Option<Layout> {
        let key = v.get("key")?.as_str()?.to_owned();
        // `""` is the top level's (`root_columns`).
        if key.is_empty() {
            return None;
        }
        let label = v.get("label").and_then(Json::as_str).filter(|l| !l.is_empty()).map_or_else(|| key.clone(), str::to_owned);
        let columns = v.get("columns").and_then(Json::as_array).unwrap_or_default().iter().filter_map(ColumnDef::from_json).collect();
        let rows = v.get("rows").and_then(Json::as_bool).unwrap_or(false);
        let icon = v.get("icon").and_then(Json::as_str).map(str::to_owned);
        let folder_icon = v.get("folder_icon").and_then(Json::as_str).map(str::to_owned);
        let ordered = v.get("ordered").and_then(Json::as_bool).unwrap_or(false);
        Some(Layout { key, label, columns, rows, icon, folder_icon, ordered })
    }

    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("key", &self.key);
        o.str("label", &self.label);
        let cols = o.key("columns");
        cols.push('[');
        for (i, c) in self.columns.iter().enumerate() {
            if i > 0 {
                cols.push(',');
            }
            c.write_json(cols);
        }
        cols.push(']');
        if self.rows {
            o.raw("rows", "true");
        }
        if let Some(icon) = &self.icon {
            o.str("icon", icon);
        }
        if let Some(icon) = &self.folder_icon {
            o.str("folder_icon", icon);
        }
        if self.ordered {
            o.raw("ordered", "true");
        }
        *out = o.finish();
    }
}

/// The layout of a plugin's top level (`root_columns`), as
/// [`PluginInfo::layout_at`] names it.
pub const TOP_LAYOUT: &str = "";

impl PluginInfo {
    /// The roles it serves: those it names, or, from a plugin that names
    /// none (every plugin before roles), `container` if it has `container`
    /// rules, otherwise `filesystem`.
    pub fn roles_or_default(&self) -> Vec<String> {
        if !self.roles.is_empty() {
            return self.roles.clone();
        }
        let role = if self.container.is_some() { manifest::role::CONTAINER } else { manifest::role::FILESYSTEM };
        vec![role.to_owned()]
    }

    /// Does the plugin implement this operation (see [`op`])?
    pub fn supports(&self, op: &str) -> bool {
        self.ops.iter().any(|o| o == op)
    }

    /// The declaration of property `key`.
    pub fn prop(&self, key: &str) -> Option<&PropDecl> {
        self.props.iter().find(|p| p.key == key)
    }

    /// The columns of folder `path`: its top level's (`""`), if it has its
    /// own, else `columns`.
    pub fn columns_of(&self, path: &str) -> &[ColumnDef] {
        self.columns_in(self.layout_at(path, None).as_deref()).unwrap_or(&self.columns)
    }

    /// The layout folder `path` uses, its `location` having named `named`:
    /// that one, if declared; else at the top level ([`TOP_LAYOUT`]) its
    /// own columns, if it has them; else none (`columns`).
    pub fn layout_at(&self, path: &str, named: Option<&str>) -> Option<String> {
        match named {
            Some(key) if self.layouts.iter().any(|l| l.key == key) => Some(key.to_owned()),
            _ if path.is_empty() && !self.root_columns.is_empty() => Some(TOP_LAYOUT.to_owned()),
            _ => None,
        }
    }

    /// The columns of layout `layout` (None: `columns`); None if it doesn't
    /// declare it.
    /// Whether layout `layout`'s folders list their items in an order of
    /// the plugin's (see [`Layout::ordered`]).
    pub fn ordered_in(&self, layout: Option<&str>) -> bool {
        layout.is_some_and(|key| self.layouts.iter().any(|l| l.key == key && l.ordered))
    }

    pub fn columns_in(&self, layout: Option<&str>) -> Option<&[ColumnDef]> {
        match layout {
            None => Some(&self.columns),
            Some(TOP_LAYOUT) => Some(&self.root_columns).filter(|c| !c.is_empty()).map(Vec::as_slice),
            Some(key) => self.layouts.iter().find(|l| l.key == key).map(|l| l.columns.as_slice()),
        }
    }

    /// How the items of folder `path` (whose `location` named layout
    /// `named`) are drawn, if the plugin says (see [`item_icon`]).
    pub fn item_icon(&self, path: &str, named: Option<&str>) -> Option<&str> {
        if path.is_empty() {
            return self.root_item_icon.as_deref();
        }
        let key = named?;
        self.layouts.iter().find(|l| l.key == key)?.icon.as_deref()
    }

    /// How a folder of layout `named` is itself drawn, if the plugin says.
    pub fn folder_icon(&self, named: Option<&str>) -> Option<&str> {
        let key = named?;
        self.layouts.iter().find(|l| l.key == key)?.folder_icon.as_deref()
    }

    /// What menus call layout `layout`.
    pub fn layout_label(&self, layout: &str) -> String {
        match layout {
            TOP_LAYOUT => "Top level".to_owned(),
            key => self.layouts.iter().find(|l| l.key == key).map_or_else(|| key.to_owned(), |l| l.label.clone()),
        }
    }

    /// Index into `Entry::values` for each column (None for derived and lazy ones).
    pub fn value_slots(&self) -> Vec<Option<usize>> {
        let mut next = 0;
        self.columns
            .iter()
            .map(|c| {
                c.is_inline().then(|| {
                    next += 1;
                    next - 1
                })
            })
            .collect()
    }
}

/// Values of lazy columns for one item, answer to a `details` request.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailItem {
    pub name: String,
    pub values: Vec<(String, Value)>,
}

// ---------------------------------------------------------------------------
// Requests (xcmd -> plugin)
// ---------------------------------------------------------------------------

/// What a new container entry keeps of its source (`add_file`, `mkdir`).
/// Absent values: the provider's own (the time of writing, its default
/// permissions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryMeta {
    /// Modification time, Unix seconds (negative before 1970).
    pub mtime: Option<i64>,
    /// Unix permission bits (`0o644`).
    pub mode: Option<u32>,
    pub hidden: bool,
}

impl EntryMeta {
    fn write_json(&self, o: &mut ObjWriter) {
        if let Some(mtime) = self.mtime {
            o.int("mtime", mtime);
        }
        if let Some(mode) = self.mode {
            o.int("mode", i64::from(mode));
        }
        if self.hidden {
            o.raw("hidden", "true");
        }
    }

    fn from_json(v: &Json) -> Result<Self, String> {
        Ok(EntryMeta {
            mtime: match v.get("mtime") {
                None => None,
                Some(mtime) => Some(mtime.as_i64().ok_or("invalid container change mtime")?),
            },
            mode: match v.get("mode") {
                None => None,
                Some(mode) => Some(
                    mode.as_u64()
                        .and_then(|mode| u32::try_from(mode).ok())
                        .ok_or("invalid container change mode")?,
                ),
            },
            hidden: v.get("hidden").and_then(Json::as_bool).unwrap_or(false),
        })
    }
}

/// How a container is written (`options` of `container_begin`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerOptions {
    /// One of [`level`]; None: the provider's default for its format.
    pub level: Option<String>,
    /// A comment for the whole container, where the format has one.
    pub comment: Option<String>,
}

impl ContainerOptions {
    pub fn is_empty(&self) -> bool {
        self.level.is_none() && self.comment.is_none()
    }
}

/// Format-neutral changes applied to a mounted container snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerChange {
    Mkdir { path: String, parents: bool, meta: EntryMeta },
    Rename { from: String, to: String },
    Delete { path: String },
    Copy { from: String, to: String },
    AddFile { path: String, input: u64, meta: EntryMeta },
    ReplaceFile { path: String, input: u64, expected: u64 },
    /// Changes what an existing entry keeps besides its bytes; with
    /// `recurse`, of everything inside a folder too. What is None stays.
    SetMeta { path: String, mtime: Option<i64>, mode: Option<ModeChange>, hidden: Option<bool>, recurse: bool },
}

impl ContainerChange {
    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        match self {
            Self::Mkdir { path, parents, meta } => {
                o.str("op", "mkdir"); o.str("path", path); o.raw("parents", if *parents { "true" } else { "false" });
                meta.write_json(&mut o);
            }
            Self::Rename { from, to } => { o.str("op", "rename"); o.str("from", from); o.str("to", to); }
            Self::Delete { path } => { o.str("op", "delete"); o.str("path", path); }
            Self::Copy { from, to } => { o.str("op", "copy"); o.str("from", from); o.str("to", to); }
            Self::AddFile { path, input, meta } => {
                o.str("op", "add_file"); o.str("path", path); o.int("input", *input as i64);
                meta.write_json(&mut o);
            }
            Self::ReplaceFile { path, input, expected } => {
                o.str("op", "replace_file"); o.str("path", path);
                o.int("input", *input as i64); o.int("expected", *expected as i64);
            }
            Self::SetMeta { path, mtime, mode, hidden, recurse } => {
                o.str("op", "set_meta"); o.str("path", path);
                if let Some(mtime) = mtime { o.int("mtime", *mtime); }
                if let Some(mode) = mode {
                    PropChange::Mode(*mode).write_json(o.key("mode"));
                }
                if let Some(hidden) = hidden { o.raw("hidden", if *hidden { "true" } else { "false" }); }
                o.raw("recurse", if *recurse { "true" } else { "false" });
            }
        }
        *out = o.finish();
    }

    fn from_json(v: &Json) -> Result<Self, String> {
        let s = |key| v.get(key).and_then(Json::as_str).map(str::to_owned)
            .ok_or_else(|| format!("invalid container change {key}"));
        let n = |key| v.get(key).and_then(Json::as_u64)
            .ok_or_else(|| format!("invalid container change {key}"));
        Ok(match s("op")?.as_str() {
            "mkdir" => Self::Mkdir {
                path: s("path")?,
                parents: v.get("parents").and_then(Json::as_bool).ok_or("invalid parents")?,
                meta: EntryMeta::from_json(v)?,
            },
            "rename" => Self::Rename { from: s("from")?, to: s("to")? },
            "delete" => Self::Delete { path: s("path")? },
            "copy" => Self::Copy { from: s("from")?, to: s("to")? },
            "add_file" => Self::AddFile { path: s("path")?, input: n("input")?, meta: EntryMeta::from_json(v)? },
            "replace_file" => Self::ReplaceFile { path: s("path")?, input: n("input")?, expected: n("expected")? },
            "set_meta" => Self::SetMeta {
                path: s("path")?,
                mtime: match v.get("mtime") {
                    None => None,
                    Some(m) => Some(m.as_i64().ok_or("invalid container change mtime")?),
                },
                mode: match v.get("mode") {
                    None => None,
                    Some(m) => match PropChange::from_json(m)? {
                        PropChange::Mode(m) => Some(m),
                        _ => return Err("invalid container change mode".into()),
                    },
                },
                hidden: v.get("hidden").and_then(Json::as_bool),
                recurse: v.get("recurse").and_then(Json::as_bool).unwrap_or(false),
            },
            _ => return Err("unknown container change".into()),
        })
    }
}


/// A column to sort a table's rows by (`rows_open`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub column: String,
    pub desc: bool,
}

/// A column of a table's rows (`schema`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridColumn {
    pub name: String,
    /// How values look: `number` (right-aligned), `text`, `bool`, `date`,
    /// `binary` (hex text).
    pub kind: String,
    /// Its type as the source writes it (`nvarchar(200)`).
    pub sql: String,
    pub null: bool,
    /// Part of the key that identifies rows.
    pub key: bool,
    /// The source can sort by it.
    pub sortable: bool,
}

impl GridColumn {
    fn write_json(&self, out: &mut String) {
        let mut o = ObjWriter::new(std::mem::take(out));
        o.str("name", &self.name);
        o.str("kind", &self.kind);
        o.str("sql", &self.sql);
        if self.null {
            o.raw("null", "true");
        }
        if self.key {
            o.raw("key", "true");
        }
        if !self.sortable {
            o.raw("sortable", "false");
        }
        *out = o.finish();
    }

    fn from_json(v: &Json) -> Option<GridColumn> {
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        let b = |k: &str, d: bool| v.get(k).and_then(Json::as_bool).unwrap_or(d);
        Some(GridColumn {
            name: s("name")?,
            kind: s("kind").unwrap_or_else(|| "text".into()),
            sql: s("sql").unwrap_or_default(),
            null: b("null", false),
            key: b("key", false),
            sortable: b("sortable", true),
        })
    }
}

/// A value in a table's row: `null`, a number, a string, a bool, or a long
/// value cut short, `{"cut":"…","len":48213}` (`len`: its full size).
#[derive(Debug, Clone, PartialEq)]
pub enum RowValue {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Cut { text: String, len: u64 },
}

impl RowValue {
    pub fn to_json(&self) -> Json {
        match self {
            RowValue::Null => Json::Null,
            RowValue::Int(i) => Json::Int(*i),
            RowValue::Float(f) => Json::Float(*f),
            RowValue::Text(t) => Json::Str(t.clone()),
            RowValue::Bool(b) => Json::Bool(*b),
            RowValue::Cut { text, len } => Json::Obj(vec![("cut".into(), Json::Str(text.clone())), ("len".into(), Json::Int(*len as i64))]),
        }
    }

    pub fn from_json(v: &Json) -> RowValue {
        match v {
            Json::Int(i) => RowValue::Int(*i),
            Json::Float(f) => RowValue::Float(*f),
            Json::Str(t) => RowValue::Text(t.clone()),
            Json::Bool(b) => RowValue::Bool(*b),
            Json::Obj(_) => RowValue::Cut {
                text: v.get("cut").and_then(Json::as_str).unwrap_or_default().to_owned(),
                len: v.get("len").and_then(Json::as_u64).unwrap_or(0),
            },
            _ => RowValue::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Starts a plugin-owned interactive PTY; its id identifies the shell.
    ShellOpen { id: u64, path: String, cols: u16, rows: u16 },
    /// Base64 terminal input; control requests use the open shell's id.
    ShellInput { id: u64, data: String },
    ShellResize { id: u64, cols: u16, rows: u16 },
    ShellCd { id: u64, path: String },
    /// Opens the rows of a table (a folder whose layout has `rows`), sorted
    /// by `sort` (empty: as the source has them). Stays open, as a shell
    /// does, until cancelled; `rows_fetch` and `cell` name it as `target`.
    RowsOpen { id: u64, path: String, sort: Vec<SortKey> },
    /// Rows `offset`… (at most `limit`) of open table `target`, once read;
    /// `to_end`: read all of them first.
    RowsFetch { id: u64, target: u64, offset: u64, limit: u64, to_end: bool },
    /// The full value of column `column` of row `row` of open table `target`.
    Cell { id: u64, target: u64, row: u64, column: String },
    /// `{"id":0,"op":"hello","protocol":1}`
    Hello { id: u64, protocol: i64 },
    /// `{"id":1,"op":"list","path":"../docs","base":"/home/me/src"}`
    ///
    /// `path` may be in any form the user typed; the plugin normalizes it
    /// (relative to `base` if relative) and reports the result in a
    /// `location` response before any items.
    List { id: u64, path: String, base: Option<String> },
    /// `{"id":2,"op":"details","path":"/x","names":["a.dll"],"columns":["version"]}`
    /// — values of lazy columns.
    Details { id: u64, path: String, names: Vec<String>, columns: Vec<String> },
    /// `{"id":3,"op":"cancel","target":1}` — no response of its own.
    Cancel { id: u64, target: u64 },
    /// `{"id":4,"op":"mkdir","path":"/home/me","name":"src/util"}` — creates
    /// folder `name` in `path`. `name` may hold several levels (separated by
    /// the plugin's separator or `/`); missing ones are created too.
    Mkdir { id: u64, path: String, name: String },
    /// `{"id":14,"op":"link","path":"/home/me/bin","name":"tool","target":"/opt/tool/tool","hard":false}`
    /// — creates in folder `path` a link named `name` to `target`: a
    /// symbolic link (`target` stored as given; a relative one is relative
    /// to `path`), or with `hard`, a hard link to the file `target` (which
    /// may be relative to `path`). Never replaces an existing item.
    /// Answered as `mkdir`: the new item, then `done` with its name.
    Link { id: u64, path: String, name: String, target: String, hard: bool },
    /// `{"id":5,"op":"rename","path":"/home/me","name":"a.txt","to":"b.txt"}`
    /// — renames an item within its folder. Never replaces an existing item.
    Rename { id: u64, path: String, name: String, to: String },
    /// `{"id":40,"op":"renames","path":"/p","steps":[{"name":"a","to":"b"}]}`
    /// — renames items of folder `path`, in the order of `steps` (name, new
    /// name), each as `rename` does (never replacing). A long operation:
    /// an `item` for each step done (`to`: the new name).
    Renames { id: u64, path: String, steps: Vec<(String, String)> },
    /// `{"id":6,"op":"delete","path":"/home/me","names":["a.txt","dir"],"trash":true}`
    /// — deletes items of folder `path` (folders with everything in them),
    /// or moves them to the trash. A long operation: see [`Response::Progress`],
    /// [`Response::Item`] and [`Response::Ask`].
    Delete { id: u64, path: String, names: Vec<String>, trash: bool },
    /// `{"id":8,"op":"copy","path":"/a","names":["x"],"dst":"/b","as":"y"}` —
    /// copies (or with `"op":"move"`, moves) items of folder `path` into
    /// folder `dst` (which may be relative to `path`). `as`: a new name, for
    /// a single item. A long operation, like `delete`.
    Copy { id: u64, path: String, names: Vec<String>, dst: String, rename_to: Option<String>, move_items: bool },
    /// `{"id":7,"op":"answer","target":6,"q":1,"choice":"skip","all":true}` —
    /// the user's answer to `ask` number `q` of request `target`; `all`:
    /// answer later questions of the same kind the same way. No response of
    /// its own.
    Answer { id: u64, target: u64, q: u64, choice: String, all: bool },
    /// Answer to a form; it has no response of its own.
    FormAnswer { id: u64, target: u64, q: u64, choice: String, values: BTreeMap<String, String> },
    /// `{"id":21,"op":"unlock_answer","target":20,"q":3,"key":"<base64>"}` —
    /// the answer to `unlock` number `q` of request `target`: the key of the
    /// saved passwords (32 bytes, base64). Without `key`: none (the user
    /// cancelled, or passwords aren't saved here); the plugin then asks for
    /// the password as usual and doesn't save it. No response of its own.
    UnlockAnswer { id: u64, target: u64, q: u64, key: Option<String> },
    /// `{"id":9,"op":"roots"}` — the places to start from (drives…), for
    /// the drive menu. Answered with `roots`, then `done`.
    Roots { id: u64 },
    /// `{"id":11,"op":"root_action","action":"new"}` — do action `action`,
    /// one of those `roots` listed (New connection…). The plugin may ask
    /// with forms; answered with `done`, whose `path` (if any) is a place
    /// to show (what it made), or `error` (`cancelled` when the user
    /// cancelled one of its forms).
    RootAction { id: u64, action: String },
    /// `{"id":13,"op":"reorder","path":"","names":["web","db","backup"]}` —
    /// the items of folder `path` (its top level, `""`) in the order the
    /// user put them in: all of them, each once. Only for plugins that
    /// announced `reorder`; answered with `done` (or `error`), and listed
    /// (in `list` and `roots`) in that order from then on.
    Reorder { id: u64, path: String, names: Vec<String> },
    /// `{"id":10,"op":"size","path":"/home/me","names":["src","docs"]}` —
    /// adds up what is in the folders `names` of `path`. Answered with
    /// `size` messages, then `done`. With `"subfolders":true` (plugins
    /// announcing `size_subfolders`), also `subsize` messages for the
    /// subfolders `subfolders` asks for.
    Size { id: u64, path: String, names: Vec<String>, subfolders: Option<SubSizes> },
    /// Reads a bounded range, or metadata alone when `length` is zero.
    Read { id: u64, path: String, offset: u64, length: u64, revision: Option<String> },
    /// Starts a staged write. The request id identifies the transaction.
    /// `mtime` (seconds since the Unix epoch; sent only to plugins with
    /// [`op::MTIME`]): the file's modification time once committed.
    WriteBegin { id: u64, path: String, size: u64, revision: Option<String>, mtime: Option<i64> },
    /// Stages expected bytes followed by replacement bytes for an exact comparison.
    WriteCompareBegin { id: u64, path: String, expected_size: u64, size: u64 },
    /// Appends base64-encoded bytes at the current staged offset.
    WriteChunk { id: u64, offset: u64, data: String },
    /// Atomically commits a completed staged write. `progress`: xcmd takes
    /// `progress` responses (`bytes` sent on) until the final one.
    WriteCommit { id: u64, progress: bool },
    /// Discards an uncommitted staged write.
    WriteAbort { id: u64 },
    /// Begin a rewrite; input bytes are concatenated in the listed order.
    ///
    /// `options` (level, comment) are sent only when set.
    ContainerBegin { id: u64, changes: Vec<ContainerChange>, inputs: Vec<u64>, options: ContainerOptions },
    /// Build the rewritten container from the complete input stream.
    ContainerCommit { id: u64 },
    /// Read a range of a completed rewrite using a distinct request ID.
    ContainerRead { id: u64, target: u64, offset: u64, length: u64 },
    /// Release a rewrite and its staged data.
    ContainerAbort { id: u64 },
    /// Removes exactly the file revision that was copied.
    RemoveIfRevision { id: u64, path: String, revision: String },
    /// Removes an empty folder without deleting its children.
    RemoveEmptyDir { id: u64, path: String },
    /// `{"id":16,"op":"set_mtime","path":"/a/dir","mtime":1700000000}` —
    /// sets an item's modification time (seconds since the Unix epoch).
    /// Answered with `done`. Requires [`op::MTIME`].
    SetMtime { id: u64, path: String, mtime: i64 },
    /// The properties of items of folder `path`.
    Props { id: u64, path: String, names: Vec<String> },
    /// Change properties of items (and, with `recurse`, of everything inside
    /// the named folders). A long operation.
    SetProps { id: u64, path: String, names: Vec<String>, set: Vec<(String, PropChange)>, recurse: bool },
    /// Users (`kind` `user`) or groups (`group`) whose name starts with `prefix`.
    Principals { id: u64, path: String, kind: String, prefix: String },
    /// Any op this version does not know; plugins answer with an `error`.
    Unknown { id: u64, op: String },
}

impl Request {
    pub fn id(&self) -> u64 {
        match *self {
            Request::ShellOpen { id, .. }
            | Request::ShellInput { id, .. }
            | Request::ShellResize { id, .. }
            | Request::ShellCd { id, .. }
            | Request::RowsOpen { id, .. }
            | Request::RowsFetch { id, .. }
            | Request::Cell { id, .. }
            | Request::Hello { id, .. }
            | Request::List { id, .. }
            | Request::Details { id, .. }
            | Request::Cancel { id, .. }
            | Request::Mkdir { id, .. }
            | Request::Link { id, .. }
            | Request::Rename { id, .. }
            | Request::Renames { id, .. }
            | Request::Delete { id, .. }
            | Request::Copy { id, .. }
            | Request::Answer { id, .. }
            | Request::FormAnswer { id, .. }
            | Request::UnlockAnswer { id, .. }
            | Request::Roots { id }
            | Request::RootAction { id, .. }
            | Request::Reorder { id, .. }
            | Request::Size { id, .. }
            | Request::Read { id, .. }
            | Request::WriteBegin { id, .. }
            | Request::WriteCompareBegin { id, .. }
            | Request::WriteChunk { id, .. }
            | Request::WriteCommit { id, .. }
            | Request::WriteAbort { id, .. }
            | Request::ContainerBegin { id, .. }
            | Request::ContainerCommit { id, .. }
            | Request::ContainerRead { id, .. }
            | Request::ContainerAbort { id, .. }
            | Request::RemoveIfRevision { id, .. }
            | Request::RemoveEmptyDir { id, .. }
            | Request::SetMtime { id, .. }
            | Request::Props { id, .. }
            | Request::SetProps { id, .. }
            | Request::Principals { id, .. }
            | Request::Unknown { id, .. } => id,
        }
    }

    pub fn to_line(&self) -> String {
        let mut o = ObjWriter::new(String::with_capacity(96));
        o.int("id", self.id() as i64);
        match self {
            Request::ShellOpen { path, cols, rows, .. } => {
                o.str("op", "shell_open"); o.str("path", path);
                o.int("cols", i64::from(*cols)); o.int("rows", i64::from(*rows));
            }
            Request::ShellInput { data, .. } => {
                o.str("op", "shell_input"); o.str("data", data);
            }
            Request::ShellResize { cols, rows, .. } => {
                o.str("op", "shell_resize");
                o.int("cols", i64::from(*cols)); o.int("rows", i64::from(*rows));
            }
            Request::ShellCd { path, .. } => {
                o.str("op", "shell_cd"); o.str("path", path);
            }
            Request::Hello { protocol, .. } => {
                o.str("op", "hello");
                o.int("protocol", *protocol);
            }
            Request::List { path, base, .. } => {
                o.str("op", "list");
                o.str("path", path);
                if let Some(b) = base {
                    o.str("base", b);
                }
            }
            Request::Details { path, names, columns, .. } => {
                o.str("op", "details");
                o.str("path", path);
                o.str_array("names", names);
                o.str_array("columns", columns);
            }
            Request::Cancel { target, .. } => {
                o.str("op", "cancel");
                o.int("target", *target as i64);
            }
            Request::RowsOpen { path, sort, .. } => {
                o.str("op", "rows_open");
                o.str("path", path);
                if !sort.is_empty() {
                    let sort = Json::Arr(
                        sort.iter()
                            .map(|k| Json::Obj(vec![("column".into(), Json::Str(k.column.clone())), ("desc".into(), Json::Bool(k.desc))]))
                            .collect(),
                    );
                    sort.write_to(o.key("sort"));
                }
            }
            Request::RowsFetch { target, offset, limit, to_end, .. } => {
                o.str("op", "rows_fetch");
                o.int("target", *target as i64);
                o.int("offset", *offset as i64);
                o.int("limit", *limit as i64);
                if *to_end {
                    o.raw("to_end", "true");
                }
            }
            Request::Cell { target, row, column, .. } => {
                o.str("op", "cell");
                o.int("target", *target as i64);
                o.int("row", *row as i64);
                o.str("column", column);
            }
            Request::Mkdir { path, name, .. } => {
                o.str("op", "mkdir");
                o.str("path", path);
                o.str("name", name);
            }
            Request::Link { path, name, target, hard, .. } => {
                o.str("op", "link");
                o.str("path", path);
                o.str("name", name);
                o.str("target", target);
                o.raw("hard", if *hard { "true" } else { "false" });
            }
            Request::Rename { path, name, to, .. } => {
                o.str("op", "rename");
                o.str("path", path);
                o.str("name", name);
                o.str("to", to);
            }
            Request::Renames { path, steps, .. } => {
                o.str("op", "renames");
                o.str("path", path);
                let out = o.key("steps");
                out.push('[');
                for (i, (name, to)) in steps.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"name\":");
                    write_string(out, name);
                    out.push_str(",\"to\":");
                    write_string(out, to);
                    out.push('}');
                }
                out.push(']');
            }
            Request::Delete { path, names, trash, .. } => {
                o.str("op", "delete");
                o.str("path", path);
                o.str_array("names", names);
                o.raw("trash", if *trash { "true" } else { "false" });
            }
            Request::Copy { path, names, dst, rename_to, move_items, .. } => {
                o.str("op", if *move_items { "move" } else { "copy" });
                o.str("path", path);
                o.str_array("names", names);
                o.str("dst", dst);
                if let Some(n) = rename_to {
                    o.str("as", n);
                }
            }
            Request::Answer { target, q, choice, all, .. } => {
                o.str("op", "answer");
                o.int("target", *target as i64);
                o.int("q", *q as i64);
                o.str("choice", choice);
                o.raw("all", if *all { "true" } else { "false" });
            }
            Request::UnlockAnswer { target, q, key, .. } => {
                o.str("op", "unlock_answer");
                o.int("target", *target as i64);
                o.int("q", *q as i64);
                if let Some(key) = key {
                    o.str("key", key);
                }
            }
            Request::FormAnswer { target, q, choice, values, .. } => {
                o.str("op", "form_answer");
                o.int("target", *target as i64);
                o.int("q", *q as i64);
                o.str("choice", choice);
                let out = o.key("values");
                out.push('{');
                for (i, (key, value)) in values.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    write_string(out, key);
                    out.push(':');
                    write_string(out, value);
                }
                out.push('}');
            }
            Request::Roots { .. } => o.str("op", "roots"),
            Request::RootAction { action, .. } => {
                o.str("op", "root_action");
                o.str("action", action);
            }
            Request::Reorder { path, names, .. } => {
                o.str("op", "reorder");
                o.str("path", path);
                o.str_array("names", names);
            }
            Request::Size { path, names, subfolders, .. } => {
                o.str("op", "size");
                o.str("path", path);
                o.str_array("names", names);
                if let Some(sub) = subfolders {
                    o.raw("subfolders", "true");
                    o.int("max_depth", i64::from(sub.max_depth));
                    o.int("min_bytes", sub.min_bytes.min(i64::MAX as u64) as i64);
                    o.int("max_reported", sub.max_reported.min(i64::MAX as u64) as i64);
                }
            }
            Request::Read { path, offset, length, revision, .. } => {
                o.str("op", "read");
                o.str("path", path);
                o.int("offset", *offset as i64);
                o.int("length", *length as i64);
                if let Some(revision) = revision {
                    o.str("revision", revision);
                }
            }
            Request::WriteBegin { path, size, revision, mtime, .. } => {
                o.str("op", "write_begin");
                o.str("path", path);
                o.int("size", *size as i64);
                if let Some(revision) = revision {
                    o.str("revision", revision);
                }
                if let Some(mtime) = mtime {
                    o.int("mtime", *mtime);
                }
            }
            Request::WriteCompareBegin { path, expected_size, size, .. } => {
                o.str("op", "write_compare_begin");
                o.str("path", path);
                o.int("expected_size", *expected_size as i64);
                o.int("size", *size as i64);
            }
            Request::WriteChunk { offset, data, .. } => {
                o.str("op", "write_chunk");
                o.int("offset", *offset as i64);
                o.str("data", data);
            }
            Request::WriteCommit { progress, .. } => {
                o.str("op", "write_commit");
                if *progress {
                    o.raw("progress", "true");
                }
            }
            Request::WriteAbort { .. } => {
                o.str("op", "write_abort");
            }
            Request::ContainerBegin { changes, inputs, options, .. } => {
                o.str("op", "container_begin");
                if !options.is_empty() {
                    let mut opts = ObjWriter::new(String::new());
                    if let Some(level) = &options.level {
                        opts.str("level", level);
                    }
                    if let Some(comment) = &options.comment {
                        opts.str("comment", comment);
                    }
                    o.raw("options", &opts.finish());
                }
                let out = o.key("changes");
                out.push('[');
                for (i, change) in changes.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    change.write_json(out);
                }
                out.push(']');
                let out = o.key("inputs");
                out.push('[');
                for (i, size) in inputs.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    out.push_str(&size.to_string());
                }
                out.push(']');
            }
            Request::ContainerCommit { .. } => o.str("op", "container_commit"),
            Request::ContainerRead { target, offset, length, .. } => {
                o.str("op", "container_read");
                o.int("target", *target as i64);
                o.int("offset", *offset as i64);
                o.int("length", *length as i64);
            }
            Request::ContainerAbort { .. } => o.str("op", "container_abort"),
            Request::RemoveIfRevision { path, revision, .. } => {
                o.str("op", "remove_if_revision");
                o.str("path", path);
                o.str("revision", revision);
            }
            Request::RemoveEmptyDir { path, .. } => {
                o.str("op", "remove_empty_dir");
                o.str("path", path);
            }
            Request::SetMtime { path, mtime, .. } => {
                o.str("op", "set_mtime");
                o.str("path", path);
                o.int("mtime", *mtime);
            }
            Request::Props { path, names, .. } => {
                o.str("op", "props");
                o.str("path", path);
                o.str_array("names", names);
            }
            Request::SetProps { path, names, set, recurse, .. } => {
                o.str("op", "set_props");
                o.str("path", path);
                o.str_array("names", names);
                props::write_changes(o.key("set"), set);
                o.raw("recurse", if *recurse { "true" } else { "false" });
            }
            Request::Principals { path, kind, prefix, .. } => {
                o.str("op", "principals");
                o.str("path", path);
                o.str("kind", kind);
                o.str("prefix", prefix);
            }
            Request::Unknown { op, .. } => {
                o.str("op", op);
            }
        }
        o.finish()
    }

    pub fn from_line(line: &str) -> Result<Request, String> {
        let v = json::parse(line)?;
        let id = v.get("id").and_then(Json::as_u64).ok_or("missing \"id\"")?;
        let op = v.get("op").and_then(Json::as_str).ok_or("missing \"op\"")?;
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        let dimension = |k: &str| -> Result<u16, String> {
            v.get(k).and_then(Json::as_u64).and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0).ok_or_else(|| format!("invalid \"{k}\""))
        };
        Ok(match op {
            "shell_open" => Request::ShellOpen { id, path: s("path").ok_or("missing \"path\"")?, cols: dimension("cols")?, rows: dimension("rows")? },
            "shell_input" => Request::ShellInput { id, data: s("data").ok_or("missing \"data\"")? },
            "shell_resize" => Request::ShellResize { id, cols: dimension("cols")?, rows: dimension("rows")? },
            "shell_cd" => Request::ShellCd { id, path: s("path").ok_or("missing \"path\"")? },
            "hello" => Request::Hello {
                id,
                protocol: v.get("protocol").and_then(Json::as_i64).unwrap_or(PROTOCOL_VERSION),
            },
            "list" => Request::List { id, path: s("path").ok_or("missing \"path\"")?, base: s("base") },
            "details" => Request::Details {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                names: str_array(v.get("names")),
                columns: str_array(v.get("columns")),
            },
            "cancel" => Request::Cancel {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
            },
            "rows_open" => Request::RowsOpen {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                sort: v
                    .get("sort")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|k| {
                        Some(SortKey {
                            column: k.get("column")?.as_str()?.to_owned(),
                            desc: k.get("desc").and_then(Json::as_bool).unwrap_or(false),
                        })
                    })
                    .collect(),
            },
            "rows_fetch" => Request::RowsFetch {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
                offset: v.get("offset").and_then(Json::as_u64).unwrap_or(0),
                limit: v.get("limit").and_then(Json::as_u64).unwrap_or(0),
                to_end: v.get("to_end").and_then(Json::as_bool).unwrap_or(false),
            },
            "cell" => Request::Cell {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
                row: v.get("row").and_then(Json::as_u64).ok_or("missing \"row\"")?,
                column: s("column").ok_or("missing \"column\"")?,
            },
            "mkdir" => Request::Mkdir {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                name: s("name").ok_or("missing \"name\"")?,
            },
            "link" => Request::Link {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                name: s("name").ok_or("missing \"name\"")?,
                target: s("target").ok_or("missing \"target\"")?,
                hard: v.get("hard").and_then(Json::as_bool).unwrap_or(false),
            },
            "rename" => Request::Rename {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                name: s("name").ok_or("missing \"name\"")?,
                to: s("to").ok_or("missing \"to\"")?,
            },
            "renames" => Request::Renames {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                steps: v
                    .get("steps")
                    .and_then(Json::as_array)
                    .ok_or("missing \"steps\"")?
                    .iter()
                    .map(|st| {
                        let f = |k: &str| st.get(k).and_then(Json::as_str).map(str::to_owned);
                        Some((f("name")?, f("to")?))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or("a step needs \"name\" and \"to\"")?,
            },
            "delete" => Request::Delete {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                names: str_array(v.get("names")),
                trash: v.get("trash").and_then(Json::as_bool).unwrap_or(false),
            },
            "copy" | "move" => Request::Copy {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                names: str_array(v.get("names")),
                dst: s("dst").ok_or("missing \"dst\"")?,
                rename_to: s("as"),
                move_items: op == "move",
            },
            "answer" => Request::Answer {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
                q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")?,
                choice: s("choice").ok_or("missing \"choice\"")?,
                all: v.get("all").and_then(Json::as_bool).unwrap_or(false),
            },
            "unlock_answer" => Request::UnlockAnswer {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
                q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")?,
                key: s("key"),
            },
            "form_answer" => {
                let mut values = BTreeMap::new();
                if let Some(raw) = v.get("values") {
                    for (key, value) in raw.as_object().ok_or("invalid \"values\"")? {
                        let value = value.as_str().ok_or("invalid form value")?;
                        if values.insert(key.clone(), value.to_owned()).is_some() {
                            return Err("duplicate form value".into());
                        }
                    }
                }
                Request::FormAnswer {
                    id,
                    target: v.get("target").and_then(Json::as_u64).ok_or("missing \"target\"")?,
                    q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")?,
                    choice: s("choice").ok_or("missing \"choice\"")?,
                    values,
                }
            },
            "roots" => Request::Roots { id },
            "root_action" => Request::RootAction { id, action: s("action").ok_or("missing \"action\"")? },
            "reorder" => Request::Reorder { id, path: s("path").unwrap_or_default(), names: str_array(v.get("names")) },
            "size" => Request::Size {
                id,
                path: s("path").unwrap_or_default(),
                names: str_array(v.get("names")),
                subfolders: v.get("subfolders").and_then(Json::as_bool).unwrap_or(false).then(|| {
                    let d = SubSizes::default();
                    SubSizes {
                        max_depth: v.get("max_depth").and_then(Json::as_u64).map_or(d.max_depth, |n| n.min(u64::from(u32::MAX)) as u32),
                        min_bytes: v.get("min_bytes").and_then(Json::as_u64).unwrap_or(d.min_bytes),
                        max_reported: v.get("max_reported").and_then(Json::as_u64).unwrap_or(d.max_reported),
                    }
                }),
            },
            "read" => Request::Read {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                offset: v.get("offset").and_then(Json::as_u64).ok_or("invalid \"offset\"")?,
                length: v.get("length").and_then(Json::as_u64).ok_or("invalid \"length\"")?,
                revision: match v.get("revision") {
                    None | Some(Json::Null) => None,
                    Some(Json::Str(value)) => Some(value.clone()),
                    _ => return Err("invalid \"revision\"".into()),
                },
            },
            "write_begin" => Request::WriteBegin {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                size: v.get("size").and_then(Json::as_u64).ok_or("invalid \"size\"")?,
                revision: match v.get("revision") {
                    None | Some(Json::Null) => None,
                    Some(Json::Str(value)) if !value.is_empty() => Some(value.clone()),
                    _ => return Err("invalid \"revision\"".into()),
                },
                mtime: match v.get("mtime") {
                    None | Some(Json::Null) => None,
                    Some(value) => Some(value.as_i64().ok_or("invalid \"mtime\"")?),
                },
            },
            "write_compare_begin" => Request::WriteCompareBegin {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                expected_size: v.get("expected_size").and_then(Json::as_u64).ok_or("invalid \"expected_size\"")?,
                size: v.get("size").and_then(Json::as_u64).ok_or("invalid \"size\"")?,
            },
            "write_chunk" => Request::WriteChunk {
                id,
                offset: v.get("offset").and_then(Json::as_u64).ok_or("invalid \"offset\"")?,
                data: s("data").ok_or("missing \"data\"")?,
            },
            "write_commit" => Request::WriteCommit { id, progress: v.get("progress").and_then(Json::as_bool).unwrap_or(false) },
            "write_abort" => Request::WriteAbort { id },
            "container_begin" => Request::ContainerBegin {
                id,
                changes: v.get("changes").and_then(Json::as_array).ok_or("invalid \"changes\"")?
                    .iter().map(ContainerChange::from_json).collect::<Result<_, _>>()?,
                inputs: v.get("inputs").and_then(Json::as_array).ok_or("invalid \"inputs\"")?
                    .iter().map(|value| value.as_u64().ok_or("invalid input size".to_owned()))
                    .collect::<Result<_, _>>()?,
                options: match v.get("options") {
                    None => ContainerOptions::default(),
                    Some(options) if options.as_object().is_some() => {
                        let text = |key: &str| -> Result<Option<String>, String> { match options.get(key) {
                            None => Ok(None),
                            Some(value) => value.as_str().map(|s| Some(s.to_owned()))
                                .ok_or_else(|| format!("invalid container option {key}")),
                        } };
                        ContainerOptions { level: text("level")?, comment: text("comment")? }
                    }
                    Some(_) => return Err("invalid \"options\"".into()),
                },
            },
            "container_commit" => Request::ContainerCommit { id },
            "container_read" => Request::ContainerRead {
                id,
                target: v.get("target").and_then(Json::as_u64).ok_or("invalid \"target\"")?,
                offset: v.get("offset").and_then(Json::as_u64).ok_or("invalid \"offset\"")?,
                length: v.get("length").and_then(Json::as_u64).filter(|length| *length > 0 && *length <= MAX_READ_BYTES)
                    .ok_or("invalid \"length\"")?,
            },
            "container_abort" => Request::ContainerAbort { id },
            "remove_if_revision" => Request::RemoveIfRevision {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                revision: s("revision").filter(|revision| !revision.is_empty()).ok_or("invalid \"revision\"")?,
            },
            "remove_empty_dir" => Request::RemoveEmptyDir { id, path: s("path").ok_or("missing \"path\"")? },
            "set_mtime" => Request::SetMtime {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                mtime: v.get("mtime").and_then(Json::as_i64).ok_or("invalid \"mtime\"")?,
            },
            "props" => Request::Props { id, path: s("path").ok_or("missing \"path\"")?, names: str_array(v.get("names")) },
            "set_props" => Request::SetProps {
                id,
                path: s("path").ok_or("missing \"path\"")?,
                names: str_array(v.get("names")),
                set: props::read_changes(v.get("set"))?,
                recurse: v.get("recurse").and_then(Json::as_bool).unwrap_or(false),
            },
            "principals" => Request::Principals {
                id,
                path: s("path").unwrap_or_default(),
                kind: s("kind").unwrap_or_else(|| "user".into()),
                prefix: s("prefix").unwrap_or_default(),
            },
            other => Request::Unknown { id, op: other.to_owned() },
        })
    }
}

// ---------------------------------------------------------------------------
// Responses (plugin -> xcmd)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    /// Optional shell selection for a listed location. None disables its terminal.
    ShellContext { id: u64, path: String, key: Option<String> },
    ShellData { id: u64, data: String },
    /// A prompt-ready shell's current directory, in plugin path syntax.
    ShellCwd { id: u64, path: String },
    /// An open table's columns, first (`rows_open`). `rows_estimate`: about
    /// how many rows it has; `cells`: full values can be read (`cell`);
    /// `note`: shown with the rows (`Dirty read`).
    Schema { id: u64, columns: Vec<GridColumn>, rows_estimate: Option<u64>, cells: bool, note: Option<String> },
    /// How far reading an open table got: rows `read` so far, all of them
    /// (`complete`), still sorting before the first, read again after
    /// being closed while idle (`reopened`).
    RowsStatus { id: u64, read: u64, complete: bool, sorting: bool, reopened: bool },
    /// Rows from `offset` (`rows_fetch`), each a value per column.
    Rows { id: u64, offset: u64, rows: Vec<Vec<RowValue>> },
    /// A full value (`cell`): text, or for binary values hex text; `cut`:
    /// longer than the plugin sends, and cut short there.
    CellValue { id: u64, text: String, binary: bool, cut: bool },
    /// `{"id":0,"type":"hello","name":"Local","protocol":1,"sep":"/","home":"/home/me","columns":[...]}`
    /// (Boxed: it comes once, and keeps every other response small.)
    Hello { id: u64, info: Box<PluginInfo> },
    /// `{"id":1,"type":"location","path":"/home/me","parent":"/home"}` — the
    /// normalized form of a `list` request's path, sent once before any
    /// items (and before an `error`, if the path itself could be normalized).
    /// Clients use this path from then on. `parent` is `null` at the top.
    /// `layout`: which of `hello`'s `layouts` the folder's items carry the
    /// values of (none: `columns`).
    Location { id: u64, path: String, parent: Option<String>, layout: Option<String> },
    /// `{"id":1,"type":"items","items":[{"n":"a.txt","k":"f","s":12,"m":1700000000}]}`
    Items { id: u64, items: Vec<Entry> },
    /// `{"id":2,"type":"details","items":[{"n":"a.dll","v":{"version":"1.2.3.4"}}]}`
    Details { id: u64, items: Vec<DetailItem> },
    /// `{"id":1,"type":"done","path":"/home","parent":"/"}` — ends a request.
    /// For `list`, `parent` is `null` when `path` is the root. For `mkdir`
    /// and `rename`, `name` is the item to select afterwards: the new name,
    /// or the first level of a nested `mkdir`.
    Done { id: u64, path: Option<String>, parent: Option<String>, name: Option<String> },
    /// `{"id":6,"type":"progress","done":3,"total":120,"bytes":4096,"total_bytes":9000,"current":"dir/f.txt","skipped":0}`
    /// — how far a long operation is. `done` items (files and folders) of
    /// `total`, and as many bytes; the totals are `null` while the plugin
    /// is still counting. `current` is the item being worked on, relative to
    /// the operation's folder. `waiting`: the operation has not started
    /// because others use the same drives; says which (e.g. `C:\`).
    Progress {
        id: u64,
        done: u64,
        total: Option<u64>,
        bytes: u64,
        total_bytes: Option<u64>,
        current: Option<String>,
        skipped: u64,
        waiting: Option<String>,
    },
    /// `{"id":6,"type":"item","name":"a.txt"}` — one of the request's
    /// `names` is finished (deleted, copied, moved), so xcmd can update the
    /// panels at once. `to`: the name it got at the destination, if that
    /// differs (a new name, "keep both").
    Item { id: u64, name: String, to: Option<String> },
    /// `{"id":6,"type":"ask","q":1,"kind":"readonly","name":"dir/f.txt","message":"…","choices":[{"key":"delete","label":"Delete"}],"all":true}`
    /// — the operation waits for an `answer` (see [`ask`]). `all`: the
    /// answer may be given for all later questions of this kind.
    /// `src` / `dst`: the two items of a name clash (`exists`).
    Ask {
        id: u64,
        q: u64,
        kind: String,
        name: String,
        message: String,
        choices: Vec<Choice>,
        all: bool,
        src: Option<ItemInfo>,
        dst: Option<ItemInfo>,
    },
    /// A request-scoped form, possibly without fields for a confirmation.
    Form { id: u64, q: u64, title: String, message: String, sections: Vec<FormSection>, fields: Vec<FormField>, choices: Vec<Choice> },
    /// `{"id":20,"type":"unlock","q":3}` — inside request `id`: the plugin
    /// needs the key of the saved passwords, kept in files by portable xcmd
    /// (`XCMD_SECRETS=file`). xcmd asks for its master password if it
    /// hasn't yet (or, at the first save, to set one), and answers with
    /// `unlock_answer`. The plugin never sees the master password.
    Unlock { id: u64, q: u64 },
    /// `{"id":9,"type":"roots","group":"Drives","items":[{"path":"C:\\","name":"C:","label":"Windows","kind":"drive"}]}`
    /// — the answer to `roots`: the places to start from, under a heading
    /// of the plugin's choosing. Each `roots` is the whole list so far; a
    /// later one replaces it (the plugin may send a quick list first, then
    /// one with volume labels that take longer to read). Optional `path`
    /// makes the heading selectable, including when there are no places.
    /// Optional `actions` (see [`RootAction`]) are shown after the places.
    Roots { id: u64, group: String, path: Option<String>, items: Vec<Root>, actions: Vec<RootAction> },
    /// `{"id":10,"type":"size","name":"src","bytes":81920,"files":12,"folders":3,"complete":true}`
    /// — how much is in folder `name` of a `size` request: the total so
    /// far while it is being added up, then (`complete`) the whole.
    /// `partial`: some folders in it could not be read (their contents are
    /// missing from the total).
    Size { id: u64, name: String, bytes: u64, files: u64, folders: u64, complete: bool, partial: bool },
    /// `{"id":10,"type":"subsize","path":"/home/me/src/util","bytes":4096,"files":2,"folders":0}`
    /// — the whole of a subfolder (by its full path) of a `size` request
    /// with `"subfolders":true`, once all of it was read.
    SubSize { id: u64, path: String, bytes: u64, files: u64, folders: u64 },
    /// Metadata and base64-encoded bytes from a `read` request.
    Data { id: u64, size: u64, revision: String, data: String },
    /// A staged write is ready for its next chunk at `offset`.
    WriteReady { id: u64, offset: u64 },
    /// Property values of items (answer to `props`; from `set_props`, the
    /// new values of each finished named item).
    Props { id: u64, items: Vec<PropItem> },
    /// Answer to `principals`.
    Principals { id: u64, items: Vec<Principal> },
    /// `{"id":1,"type":"error","code":"access_denied","message":"Access denied"}`
    /// — ends a request. `code` is optional, see [`code`].
    Error { id: u64, message: String, code: Option<String> },
}

impl Response {
    /// An `error` response with a code.
    pub fn error(id: u64, code: &str, message: impl Into<String>) -> Response {
        Response::Error { id, message: message.into(), code: Some(code.to_owned()) }
    }

    /// The `code` of an `error` response.
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Response::Error { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    pub fn id(&self) -> u64 {
        match *self {
            Response::ShellContext { id, .. }
            | Response::ShellData { id, .. }
            | Response::ShellCwd { id, .. }
            | Response::Schema { id, .. }
            | Response::RowsStatus { id, .. }
            | Response::Rows { id, .. }
            | Response::CellValue { id, .. }
            | Response::Hello { id, .. }
            | Response::Location { id, .. }
            | Response::Items { id, .. }
            | Response::Details { id, .. }
            | Response::Done { id, .. }
            | Response::Progress { id, .. }
            | Response::Item { id, .. }
            | Response::Ask { id, .. }
            | Response::Form { id, .. }
            | Response::Unlock { id, .. }
            | Response::Roots { id, .. }
            | Response::Size { id, .. }
            | Response::SubSize { id, .. }
            | Response::Data { id, .. }
            | Response::WriteReady { id, .. }
            | Response::Props { id, .. }
            | Response::Principals { id, .. }
            | Response::Error { id, .. } => id,
        }
    }

    pub fn to_line(&self) -> String {
        let cap = match self {
            Response::Items { items, .. } => 64 + items.len() * 72,
            _ => 128,
        };
        let mut o = ObjWriter::new(String::with_capacity(cap));
        o.int("id", self.id() as i64);
        match self {
            Response::ShellContext { path, key, .. } => {
                o.str("type", "shell_context"); o.str("path", path);
                if let Some(key) = key { o.str("key", key); }
            }
            Response::ShellData { data, .. } => {
                o.str("type", "shell_data"); o.str("data", data);
            }
            Response::ShellCwd { path, .. } => {
                o.str("type", "shell_cwd"); o.str("path", path);
            }
            Response::Hello { info, .. } => {
                o.str("type", "hello");
                o.str("name", &info.name);
                if let Some(version) = &info.version { o.str("version", version); }
                o.int("protocol", info.protocol);
                o.str("sep", &info.sep);
                o.str("home", &info.home);
                if let Some(name) = &info.root_name { o.str("root_name", name); }
                if let Some(icon) = &info.root_icon { o.str("root_icon", icon); }
                if !info.ops.is_empty() {
                    o.str_array("ops", &info.ops);
                }
                info.names.write_json(o.key("names"));
                if info.local {
                    o.raw("local", "true");
                }
                if let Some(container) = &info.container {
                    let mut rules = container.write_match();
                    if let Some(create) = container.write_create() {
                        rules.pop();
                        if rules.len() > 1 { rules.push(','); }
                        rules.push_str("\"create\":");
                        rules.push_str(&create);
                        rules.push('}');
                    }
                    o.raw("container", &rules);
                }
                if let Some(package) = &info.package { o.str("package", package); }
                if let Some(contribution) = &info.contribution { o.str("contribution", contribution); }
                if !info.roles.is_empty() { o.str_array("roles", &info.roles); }
                if !info.actions.is_empty() {
                    let out = o.key("actions");
                    out.push('[');
                    for (i, action) in info.actions.iter().enumerate() {
                        if i > 0 { out.push(','); }
                        action.write_json(out);
                    }
                    out.push(']');
                }
                let out = o.key("columns");
                out.push('[');
                for (i, c) in info.columns.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    c.write_json(out);
                }
                out.push(']');
                if !info.props.is_empty() {
                    let out = o.key("props");
                    out.push('[');
                    for (i, p) in info.props.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        p.write_json(out);
                    }
                    out.push(']');
                }
                if !info.root_columns.is_empty() {
                    let out = o.key("root_columns");
                    out.push('[');
                    for (i, c) in info.root_columns.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        c.write_json(out);
                    }
                    out.push(']');
                }
                if let Some(icon) = &info.root_item_icon {
                    o.str("root_item_icon", icon);
                }
                if !info.layouts.is_empty() {
                    let out = o.key("layouts");
                    out.push('[');
                    for (i, l) in info.layouts.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        l.write_json(out);
                    }
                    out.push(']');
                }
            }
            Response::Location { path, parent, layout, .. } => {
                o.str("type", "location");
                o.str("path", path);
                match parent {
                    Some(p) => o.str("parent", p),
                    None => o.raw("parent", "null"),
                }
                if let Some(layout) = layout {
                    o.str("layout", layout);
                }
            }
            Response::Items { items, .. } => {
                o.str("type", "items");
                let out = o.key("items");
                out.push('[');
                for (i, e) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    e.write_json(out);
                }
                out.push(']');
            }
            Response::Details { items, .. } => {
                o.str("type", "details");
                let out = o.key("items");
                out.push('[');
                for (i, d) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"n\":");
                    write_string(out, &d.name);
                    out.push_str(",\"v\":{");
                    for (j, (k, v)) in d.values.iter().enumerate() {
                        if j > 0 {
                            out.push(',');
                        }
                        write_string(out, k);
                        out.push(':');
                        v.write_json(out);
                    }
                    out.push_str("}}");
                }
                out.push(']');
            }
            Response::Done { path, parent, name, .. } => {
                o.str("type", "done");
                if let Some(p) = path {
                    o.str("path", p);
                }
                match parent {
                    Some(p) => o.str("parent", p),
                    None => o.raw("parent", "null"),
                }
                if let Some(n) = name {
                    o.str("name", n);
                }
            }
            Response::Progress { done, total, bytes, total_bytes, current, skipped, waiting, .. } => {
                o.str("type", "progress");
                o.int("done", *done as i64);
                o.raw("total", &total.map_or("null".to_owned(), |t| t.to_string()));
                o.int("bytes", *bytes as i64);
                o.raw("total_bytes", &total_bytes.map_or("null".to_owned(), |t| t.to_string()));
                if let Some(c) = current {
                    o.str("current", c);
                }
                o.int("skipped", *skipped as i64);
                if let Some(w) = waiting {
                    o.str("waiting", w);
                }
            }
            Response::Item { name, to, .. } => {
                o.str("type", "item");
                o.str("name", name);
                if let Some(t) = to {
                    o.str("to", t);
                }
            }
            Response::Ask { q, kind, name, message, choices, all, src, dst, .. } => {
                o.str("type", "ask");
                o.int("q", *q as i64);
                o.str("kind", kind);
                o.str("name", name);
                o.str("message", message);
                let out = o.key("choices");
                out.push('[');
                for (i, c) in choices.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"key\":");
                    write_string(out, &c.key);
                    out.push_str(",\"label\":");
                    write_string(out, &c.label);
                    out.push('}');
                }
                out.push(']');
                o.raw("all", if *all { "true" } else { "false" });
                if let Some(i) = src {
                    i.write_json(o.key("src"));
                }
                if let Some(i) = dst {
                    i.write_json(o.key("dst"));
                }
            }
            Response::Unlock { q, .. } => {
                o.str("type", "unlock");
                o.int("q", *q as i64);
            }
            Response::Form { q, title, message, sections, fields, choices, .. } => {
                o.str("type", "form");
                o.int("q", *q as i64);
                o.str("title", title);
                o.str("message", message);
                if !sections.is_empty() {
                    let out = o.key("sections");
                    out.push('[');
                    for (i, section) in sections.iter().enumerate() {
                        if i != 0 { out.push(','); }
                        let mut s = ObjWriter::new(String::new());
                        s.str("key", &section.key);
                        s.str("label", &section.label);
                        s.raw("open", if section.open { "true" } else { "false" });
                        s.str("summary", &section.summary);
                        s.str("empty", &section.empty);
                        out.push_str(&s.finish());
                    }
                    out.push(']');
                }
                let out = o.key("fields");
                out.push('[');
                for (i, field) in fields.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    let mut f = ObjWriter::new(String::new());
                    f.str("key", &field.key);
                    f.str("label", &field.label);
                    f.str("value", &field.value);
                    f.raw("secret", if field.secret { "true" } else { "false" });
                    f.raw("required", if field.required { "true" } else { "false" });
                    if let Some(section) = &field.section {
                        f.str("section", section);
                    }
                    if !field.suggestions.is_empty() {
                        let out = f.key("suggestions");
                        out.push('[');
                        for (i, suggestion) in field.suggestions.iter().enumerate() {
                            if i != 0 { out.push(','); }
                            let mut s = ObjWriter::new(String::new());
                            s.str("label", &suggestion.label);
                            let mut values = ObjWriter::new(String::new());
                            for (key, value) in &suggestion.values {
                                values.str(key, value);
                            }
                            s.raw("values", &values.finish());
                            out.push_str(&s.finish());
                        }
                        out.push(']');
                    }
                    out.push_str(&f.finish());
                }
                out.push(']');
                let out = o.key("choices");
                out.push('[');
                for (i, choice) in choices.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    let mut c = ObjWriter::new(String::new());
                    c.str("key", &choice.key);
                    c.str("label", &choice.label);
                    out.push_str(&c.finish());
                }
                out.push(']');
            }
            Response::Roots { group, path, items, actions, .. } => {
                o.str("type", "roots");
                o.str("group", group);
                if let Some(path) = path { o.str("path", path); }
                let out = o.key("items");
                out.push('[');
                for (i, r) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    r.write_json(out);
                }
                out.push(']');
                if !actions.is_empty() {
                    let out = o.key("actions");
                    out.push('[');
                    for (i, a) in actions.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        a.write_json(out);
                    }
                    out.push(']');
                }
            }
            Response::Size { name, bytes, files, folders, complete, partial, .. } => {
                o.str("type", "size");
                o.str("name", name);
                o.int("bytes", *bytes as i64);
                o.int("files", *files as i64);
                o.int("folders", *folders as i64);
                o.raw("complete", if *complete { "true" } else { "false" });
                if *partial {
                    o.raw("partial", "true");
                }
            }
            Response::SubSize { path, bytes, files, folders, .. } => {
                o.str("type", "subsize");
                o.str("path", path);
                o.int("bytes", *bytes as i64);
                o.int("files", *files as i64);
                o.int("folders", *folders as i64);
            }
            Response::Schema { columns, rows_estimate, cells, note, .. } => {
                o.str("type", "schema");
                let out = o.key("columns");
                out.push('[');
                for (i, c) in columns.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    c.write_json(out);
                }
                out.push(']');
                if let Some(n) = rows_estimate {
                    o.int("rows_estimate", *n as i64);
                }
                if *cells {
                    o.raw("cells", "true");
                }
                if let Some(note) = note {
                    o.str("note", note);
                }
            }
            Response::RowsStatus { read, complete, sorting, reopened, .. } => {
                o.str("type", "rows_status");
                o.int("read", *read as i64);
                o.raw("complete", if *complete { "true" } else { "false" });
                if *sorting {
                    o.raw("sorting", "true");
                }
                if *reopened {
                    o.raw("reopened", "true");
                }
            }
            Response::Rows { offset, rows, .. } => {
                o.str("type", "rows");
                o.int("offset", *offset as i64);
                Json::Arr(rows.iter().map(|r| Json::Arr(r.iter().map(RowValue::to_json).collect())).collect()).write_to(o.key("rows"));
            }
            Response::CellValue { text, binary, cut, .. } => {
                o.str("type", "cell");
                o.str("text", text);
                if *binary {
                    o.raw("binary", "true");
                }
                if *cut {
                    o.raw("cut", "true");
                }
            }
            Response::Data { size, revision, data, .. } => {
                o.str("type", "data");
                o.int("size", *size as i64);
                o.str("revision", revision);
                o.str("data", data);
            }
            Response::WriteReady { offset, .. } => {
                o.str("type", "write_ready");
                o.int("offset", *offset as i64);
            }
            Response::Props { items, .. } => {
                o.str("type", "props");
                props::write_items(o.key("items"), items);
            }
            Response::Principals { items, .. } => {
                o.str("type", "principals");
                let out = o.key("items");
                out.push('[');
                for (i, p) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    PropValue::Principal { id: p.id.clone(), name: p.name.clone() }.write_json(out);
                }
                out.push(']');
            }
            Response::Error { message, code, .. } => {
                o.str("type", "error");
                if let Some(c) = code {
                    o.str("code", c);
                }
                o.str("message", message);
            }
        }
        o.finish()
    }

    pub fn from_line(line: &str) -> Result<Response, String> {
        let v = json::parse(line)?;
        let id = v.get("id").and_then(Json::as_u64).ok_or("missing \"id\"")?;
        let ty = v.get("type").and_then(Json::as_str).ok_or("missing \"type\"")?;
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        Ok(match ty {
            "hello" => Response::Hello {
                id,
                info: Box::new(PluginInfo {
                    name: s("name").unwrap_or_else(|| "plugin".into()),
                    version: s("version"),
                    protocol: v.get("protocol").and_then(Json::as_i64).unwrap_or(PROTOCOL_VERSION),
                    sep: s("sep").unwrap_or_else(|| "/".into()),
                    home: s("home").unwrap_or_default(),
                    root_name: s("root_name"),
                    root_icon: s("root_icon"),
                    ops: str_array(v.get("ops")),
                    names: NameRules::from_json(v.get("names"), s("sep").as_deref().unwrap_or("/")),
                    local: v.get("local").and_then(Json::as_bool).unwrap_or(false),
                    container: match v.get("container") {
                        Some(rules) if rules.as_object().is_some() => Some(ContainerRules::from_json(rules, rules.get("create"))?),
                        _ => None,
                    },
                    package: s("package"),
                    contribution: s("contribution"),
                    roles: str_array(v.get("roles")),
                    actions: v.get("actions").and_then(Json::as_array).unwrap_or_default().iter().filter_map(RootAction::from_json).collect(),
                    columns: v
                        .get("columns")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(ColumnDef::from_json)
                        .collect(),
                    root_columns: v
                        .get("root_columns")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(ColumnDef::from_json)
                        .collect(),
                    root_item_icon: s("root_item_icon"),
                    layouts: v
                        .get("layouts")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(Layout::from_json)
                        .collect(),
                    props: v
                        .get("props")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(PropDecl::from_json)
                        .collect(),
                }),
            },
            "shell_context" => Response::ShellContext {
                id, path: s("path").ok_or("missing \"path\"")?,
                key: match v.get("key") {
                    None | Some(Json::Null) => None,
                    Some(Json::Str(key)) => Some(key.clone()),
                    _ => return Err("invalid \"key\"".into()),
                },
            },
            "shell_data" => Response::ShellData { id, data: s("data").ok_or("missing \"data\"")? },
            "shell_cwd" => Response::ShellCwd { id, path: s("path").ok_or("missing \"path\"")? },
            "items" => Response::Items {
                id,
                items: v
                    .get("items")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Entry::from_json)
                    .collect(),
            },
            "details" => Response::Details {
                id,
                items: v
                    .get("items")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|d| {
                        let name = d.get("n")?.as_str()?.to_owned();
                        let values = d
                            .get("v")
                            .and_then(Json::as_object)
                            .unwrap_or_default()
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::from_json(v)))
                            .collect();
                        Some(DetailItem { name, values })
                    })
                    .collect(),
            },
            "location" => Response::Location { id, path: s("path").ok_or("missing \"path\"")?, parent: s("parent"), layout: s("layout") },
            "progress" => {
                let n = |k: &str| v.get(k).and_then(Json::as_u64);
                Response::Progress {
                    id,
                    done: n("done").unwrap_or(0),
                    total: n("total"),
                    bytes: n("bytes").unwrap_or(0),
                    total_bytes: n("total_bytes"),
                    current: s("current"),
                    skipped: n("skipped").unwrap_or(0),
                    waiting: s("waiting"),
                }
            }
            "item" => Response::Item { id, name: s("name").ok_or("missing \"name\"")?, to: s("to") },
            "ask" => Response::Ask {
                id,
                q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")?,
                kind: s("kind").unwrap_or_default(),
                name: s("name").unwrap_or_default(),
                message: s("message").unwrap_or_default(),
                choices: v
                    .get("choices")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|c| {
                        let key = c.get("key")?.as_str()?;
                        Some(Choice::new(key, c.get("label").and_then(Json::as_str).unwrap_or(key)))
                    })
                    .collect(),
                all: v.get("all").and_then(Json::as_bool).unwrap_or(false),
                src: ItemInfo::from_json(v.get("src")),
                dst: ItemInfo::from_json(v.get("dst")),
            },
            "form" => {
                let sections = parse_sections(v.get("sections"))?;
                let mut keys = HashSet::new();
                let fields = v.get("fields").and_then(Json::as_array).ok_or("invalid \"fields\"")?
                    .iter().map(|field| {
                        field.as_object().ok_or("invalid form field")?;
                        let key = field.get("key").and_then(Json::as_str).filter(|s| !s.is_empty()).ok_or("invalid field key")?;
                        if !keys.insert(key.to_owned()) { return Err("duplicate field key"); }
                        let label = field.get("label").and_then(Json::as_str).ok_or("invalid field label")?;
                        let value = match field.get("value") {
                            None => "",
                            Some(v) => v.as_str().ok_or("invalid field value")?,
                        };
                        let flag = |name| match field.get(name) {
                            None => Ok(false),
                            Some(v) => v.as_bool().ok_or("invalid field flag"),
                        };
                        let required = flag("required")?;
                        let section = match field.get("section") {
                            None => None,
                            Some(v) => {
                                let key = v.as_str().ok_or("invalid field section")?;
                                if !sections.iter().any(|s| s.key == key) { return Err("unknown field section"); }
                                if required { return Err("a field in a section can't be required"); }
                                Some(key.to_owned())
                            }
                        };
                        let suggestions = parse_suggestions(field.get("suggestions"))?;
                        Ok(FormField { key: key.into(), label: label.into(), value: value.into(), secret: flag("secret")?, required, section, suggestions })
                    }).collect::<Result<Vec<_>, &str>>()?;
                // Neither a suggestion nor a summary has to do with secrets.
                let plain = |key: &str| fields.iter().any(|f| f.key == key && !f.secret);
                if !fields.iter().flat_map(|f| &f.suggestions).flat_map(|s| s.values.keys()).all(|k| plain(k)) {
                    return Err("a suggestion is for an unknown or secret field".into());
                }
                for section in &sections {
                    let mut rest = section.summary.as_str();
                    while let Some((_, key, after)) = placeholder(rest) {
                        if !plain(key) { return Err("a summary names an unknown or secret field".into()); }
                        rest = after;
                    }
                }
                let mut keys = HashSet::new();
                let choices = v.get("choices").and_then(Json::as_array).ok_or("invalid \"choices\"")?
                    .iter().map(|choice| {
                        choice.as_object().ok_or("invalid form choice")?;
                        let key = choice.get("key").and_then(Json::as_str).filter(|s| !s.is_empty()).ok_or("invalid choice key")?;
                        if !keys.insert(key.to_owned()) { return Err("duplicate choice key"); }
                        let label = choice.get("label").and_then(Json::as_str).ok_or("invalid choice label")?;
                        Ok(Choice::new(key, label))
                    }).collect::<Result<Vec<_>, &str>>()?;
                if choices.is_empty() { return Err("form has no choices".into()); }
                Response::Form {
                    id,
                    q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")?,
                    title: s("title").ok_or("missing \"title\"")?,
                    message: s("message").ok_or("missing \"message\"")?,
                    sections, fields, choices,
                }
            },
            "unlock" => Response::Unlock { id, q: v.get("q").and_then(Json::as_u64).ok_or("missing \"q\"")? },
            "done" => Response::Done { id, path: s("path"), parent: s("parent"), name: s("name") },
            "size" => Response::Size {
                id,
                name: s("name").ok_or("size without \"name\"")?,
                bytes: v.get("bytes").and_then(Json::as_u64).unwrap_or(0),
                files: v.get("files").and_then(Json::as_u64).unwrap_or(0),
                folders: v.get("folders").and_then(Json::as_u64).unwrap_or(0),
                complete: v.get("complete").and_then(Json::as_bool).unwrap_or(false),
                partial: v.get("partial").and_then(Json::as_bool).unwrap_or(false),
            },
            "subsize" => Response::SubSize {
                id,
                path: s("path").ok_or("subsize without \"path\"")?,
                bytes: v.get("bytes").and_then(Json::as_u64).unwrap_or(0),
                files: v.get("files").and_then(Json::as_u64).unwrap_or(0),
                folders: v.get("folders").and_then(Json::as_u64).unwrap_or(0),
            },
            "schema" => Response::Schema {
                id,
                columns: v.get("columns").and_then(Json::as_array).unwrap_or_default().iter().filter_map(GridColumn::from_json).collect(),
                rows_estimate: v.get("rows_estimate").and_then(Json::as_u64),
                cells: v.get("cells").and_then(Json::as_bool).unwrap_or(false),
                note: s("note"),
            },
            "rows_status" => Response::RowsStatus {
                id,
                read: v.get("read").and_then(Json::as_u64).unwrap_or(0),
                complete: v.get("complete").and_then(Json::as_bool).unwrap_or(false),
                sorting: v.get("sorting").and_then(Json::as_bool).unwrap_or(false),
                reopened: v.get("reopened").and_then(Json::as_bool).unwrap_or(false),
            },
            "rows" => Response::Rows {
                id,
                offset: v.get("offset").and_then(Json::as_u64).unwrap_or(0),
                rows: v
                    .get("rows")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .map(|r| r.as_array().unwrap_or_default().iter().map(RowValue::from_json).collect())
                    .collect(),
            },
            "cell" => Response::CellValue {
                id,
                text: s("text").unwrap_or_default(),
                binary: v.get("binary").and_then(Json::as_bool).unwrap_or(false),
                cut: v.get("cut").and_then(Json::as_bool).unwrap_or(false),
            },
            "data" => Response::Data {
                id,
                size: v.get("size").and_then(Json::as_u64).ok_or("data without valid \"size\"")?,
                revision: s("revision").ok_or("data without \"revision\"")?,
                data: s("data").ok_or("data without \"data\"")?,
            },
            "write_ready" => Response::WriteReady {
                id,
                offset: v.get("offset").and_then(Json::as_u64).ok_or("write_ready without valid \"offset\"")?,
            },
            "roots" => Response::Roots {
                id,
                group: s("group").unwrap_or_default(),
                path: s("path"),
                items: v.get("items").and_then(Json::as_array).unwrap_or_default().iter().filter_map(Root::from_json).collect(),
                actions: v.get("actions").and_then(Json::as_array).unwrap_or_default().iter().filter_map(RootAction::from_json).collect(),
            },
            "props" => Response::Props { id, items: props::read_items(v.get("items")) },
            "principals" => Response::Principals {
                id,
                items: v
                    .get("items")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|p| match PropValue::from_json(p) {
                        PropValue::Principal { id, name } => Some(Principal { id, name }),
                        _ => None,
                    })
                    .collect(),
            },
            "error" => Response::Error {
                id,
                message: s("message").unwrap_or_else(|| "unknown error".into()),
                code: s("code"),
            },
            other => return Err(format!("unknown response type {other:?}")),
        })
    }
}

fn str_array(v: Option<&Json>) -> Vec<String> {
    v.and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

/// Streaming writer for a flat JSON object.
struct ObjWriter {
    out: String,
    first: bool,
}

impl ObjWriter {
    fn new(mut out: String) -> Self {
        out.push('{');
        ObjWriter { out, first: true }
    }

    fn key(&mut self, k: &str) -> &mut String {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        write_string(&mut self.out, k);
        self.out.push(':');
        &mut self.out
    }

    fn str(&mut self, k: &str, v: &str) {
        self.key(k);
        write_string(&mut self.out, v);
    }

    fn int(&mut self, k: &str, v: i64) {
        self.key(k).push_str(&v.to_string());
    }

    fn raw(&mut self, k: &str, v: &str) {
        self.key(k).push_str(v);
    }

    fn str_array(&mut self, k: &str, items: &[String]) {
        let out = self.key(k);
        out.push('[');
        for (i, s) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_string(out, s);
        }
        out.push(']');
    }

    fn finish(mut self) -> String {
        self.out.push('}');
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_round_trip_and_default_optional_values() {
        let form = Response::Form {
            id: 8, q: 2, title: "Connect".into(), message: "Credentials".into(),
            sections: Vec::new(), fields: vec![FormField { key: "password".into(), label: "Password".into(), value: "x\"y".into(), secret: true, required: true, ..Default::default() }],
            choices: vec![Choice::new("ok", "Connect")],
        };
        assert_eq!(Response::from_line(&form.to_line()).unwrap(), form);
        let answer = Request::FormAnswer { id: 9, target: 8, q: 2, choice: "ok".into(), values: BTreeMap::from([("password".into(), "x\"y".into())]) };
        assert_eq!(Request::from_line(&answer.to_line()).unwrap(), answer);
        let form = Response::from_line(r#"{"id":1,"type":"form","q":1,"title":"Confirm","message":"","fields":[{"key":"x","label":"X"}],"choices":[{"key":"ok","label":"OK"}]}"#).unwrap();
        let Response::Form { fields, .. } = form else { panic!("expected form") };
        assert_eq!(fields[0].value, "");
        assert!(!fields[0].secret && !fields[0].required);
        assert!(matches!(Request::from_line(r#"{"id":2,"op":"form_answer","target":1,"q":1,"choice":"ok"}"#), Ok(Request::FormAnswer { values, .. }) if values.is_empty()));
        assert!(Response::from_line(r#"{"id":1,"type":"form","q":1,"title":"Confirm","message":"","fields":[],"choices":[{"key":"ok","label":"OK"}]}"#).is_ok());
    }

    #[test]
    fn forms_have_sections_and_suggestions() {
        let field = |key: &str, section: Option<&str>| FormField { key: key.into(), label: key.into(), section: section.map(Into::into), ..Default::default() };
        let known = Suggestion { label: "alice@bastion".into(), values: BTreeMap::from([("host".into(), "bastion".into()), ("user".into(), "alice".into())]) };
        let ssh = FormSection { key: "ssh".into(), label: "SSH tunnel".into(), open: false, summary: "{user}@{host}".into(), empty: "none".into() };
        let form = Response::Form {
            id: 8, q: 2, title: "New connection".into(), message: String::new(),
            sections: vec![ssh.clone()],
            fields: vec![field("server", None), FormField { suggestions: vec![known.clone()], ..field("host", Some("ssh")) }, field("user", Some("ssh"))],
            choices: vec![Choice::new("save", "Save")],
        };
        assert_eq!(Response::from_line(&form.to_line()).unwrap(), form);
        let Response::Form { mut fields, .. } = form else { unreachable!() };
        assert_eq!(ssh.summary_of(&fields), "none");
        known.fill(&mut fields);
        assert_eq!(ssh.summary_of(&fields), "alice@bastion");
        assert_eq!(fields[0].value, "", "only the fields it has values for");

        let line = |sections: &str, field: &str| format!(
            r#"{{"id":1,"type":"form","q":1,"title":"T","message":"","sections":[{sections}],"fields":[{{"key":"p","label":"P","secret":true}},{field}],"choices":[{{"key":"ok","label":"OK"}}]}}"#
        );
        let section = r#"{"key":"s","label":"S"}"#;
        assert!(Response::from_line(&line(section, r#"{"key":"x","label":"X","section":"s"}"#)).is_ok());
        for (sections, field) in [
            (section, r#"{"key":"x","label":"X","section":"other"}"#),
            (section, r#"{"key":"x","label":"X","section":"s","required":true}"#),
            (r#"{"key":"s","label":"S"},{"key":"s","label":"T"}"#, r#"{"key":"x","label":"X"}"#),
            (r#"{"key":"s","label":"S","summary":"{p}"}"#, r#"{"key":"x","label":"X"}"#),
            (r#"{"key":"s","label":"S","summary":"{gone}"}"#, r#"{"key":"x","label":"X"}"#),
            (section, r#"{"key":"x","label":"X","suggestions":[{"label":"L","values":{"p":"v"}}]}"#),
            (section, r#"{"key":"x","label":"X","suggestions":[{"label":"L","values":{"gone":"v"}}]}"#),
            (section, r#"{"key":"x","label":"X","suggestions":[{"values":{"x":"v"}}]}"#),
        ] {
            assert!(Response::from_line(&line(sections, field)).is_err(), "{sections} {field}");
        }
    }

    #[test]
    fn unlocks_round_trip() {
        let unlock = Response::Unlock { id: 20, q: 3 };
        assert_eq!(unlock.to_line(), r#"{"id":20,"type":"unlock","q":3}"#);
        assert_eq!(Response::from_line(&unlock.to_line()).unwrap(), unlock);
        for key in [Some("a2V5".to_owned()), None] {
            let answer = Request::UnlockAnswer { id: 21, target: 20, q: 3, key };
            assert_eq!(Request::from_line(&answer.to_line()).unwrap(), answer);
        }
        assert!(Response::from_line(r#"{"id":20,"type":"unlock"}"#).is_err());
    }

    #[test]
    fn malformed_form_fields_and_answers_are_rejected() {
        for field in [r#"{"key":"x","label":"X","secret":"yes"}"#, r#"{"key":"x","label":"X","value":12}"#, r#"{"key":"x"}"#, r#"null"#] {
            let line = format!(r#"{{"id":1,"type":"form","q":1,"title":"T","message":"","fields":[{field}],"choices":[{{"key":"ok","label":"OK"}}]}}"#);
            assert!(Response::from_line(&line).is_err(), "{field}");
        }
        assert!(Response::from_line(r#"{"id":1,"type":"form","q":1,"title":"T","message":"","fields":[{"key":"x","label":"X"},{"key":"x","label":"Y"}],"choices":[{"key":"ok","label":"OK"}]}"#).is_err());
        assert!(Request::from_line(r#"{"id":2,"op":"form_answer","target":1,"q":1,"choice":"ok","values":{"x":2}}"#).is_err());
    }

    fn entry(name: &str, kind: Kind) -> Entry {
        Entry {
            name: name.into(),
            kind,
            hidden: true,
            link: false,
            values: vec![Value::Int(42), Value::Null, Value::Text("x\"y".into()), Value::Float(1.5), Value::Int(1_700_000_000)],
        }
    }

    #[test]
    fn request_roundtrip() {
        let reqs = [
            Request::ShellOpen { id: 80, path: "/host/dir".into(), cols: 120, rows: 40 },
            Request::ShellInput { id: 80, data: "aGkN".into() },
            Request::ShellResize { id: 80, cols: 90, rows: 30 },
            Request::ShellCd { id: 80, path: "/host/a 'quote'".into() },
            Request::Hello { id: 0, protocol: 1 },
            Request::List { id: 1, path: "C:\\Users\\\"me\"".into(), base: None },
            Request::List { id: 1, path: "..\\docs".into(), base: Some("C:\\src".into()) },
            Request::Details { id: 2, path: "/x".into(), names: vec!["a.dll".into()], columns: vec!["version".into()] },
            Request::Cancel { id: 3, target: 1 },
            Request::Mkdir { id: 4, path: "/home/me".into(), name: "src/util".into() },
            Request::Link { id: 14, path: "/home/me".into(), name: "a \"b\"".into(), target: "../x/y".into(), hard: false },
            Request::Link { id: 14, path: "C:\\x".into(), name: "b".into(), target: "C:\\y\\a.txt".into(), hard: true },
            Request::Rename { id: 5, path: "C:\\x".into(), name: "a \"b\".txt".into(), to: "c.txt".into() },
            Request::Renames { id: 5, path: "C:\\x".into(), steps: vec![("a \"b\".txt".into(), "c.txt".into()), ("c".into(), "d".into())] },
            Request::Renames { id: 5, path: "/".into(), steps: vec![] },
            Request::Delete { id: 6, path: "/x".into(), names: vec!["a".into(), "b c".into()], trash: true },
            Request::Delete { id: 6, path: "/x".into(), names: vec![], trash: false },
            Request::Answer { id: 7, target: 6, q: 1, choice: "skip".into(), all: true },
            Request::Roots { id: 9 },
            Request::RootAction { id: 11, action: "new".into() },
            Request::Reorder { id: 13, path: String::new(), names: vec!["web".into(), "db".into()] },
            Request::RowsOpen { id: 50, path: "/prod/Sales/Tables/dbo.Customers".into(), sort: vec![] },
            Request::RowsOpen {
                id: 50,
                path: "/p".into(),
                sort: vec![SortKey { column: "Name".into(), desc: true }, SortKey { column: "Id".into(), desc: false }],
            },
            Request::RowsFetch { id: 51, target: 50, offset: 2000, limit: 200, to_end: false },
            Request::RowsFetch { id: 52, target: 50, offset: 0, limit: 0, to_end: true },
            Request::Cell { id: 53, target: 50, row: 2001, column: "Photo".into() },
            Request::Size { id: 10, path: "/x".into(), names: vec!["a".into(), "b c".into()], subfolders: None },
            Request::Size { id: 10, path: "/x".into(), names: vec!["a".into()], subfolders: Some(SubSizes::default()) },
            Request::Size { id: 10, path: "/x".into(), names: vec![], subfolders: Some(SubSizes { max_depth: 0, min_bytes: 0, max_reported: 5 }) },
            Request::Read { id: 11, path: "/bucket/key".into(), offset: 2, length: 3, revision: Some("\"etag\"".into()) },
            Request::WriteBegin { id: 12, path: "/bucket/key".into(), size: 3, revision: Some("\"etag\"".into()), mtime: None },
            Request::WriteBegin { id: 13, path: "/bucket/new".into(), size: 0, revision: None, mtime: Some(1_700_000_000) },
            Request::WriteBegin { id: 13, path: "/old".into(), size: 0, revision: None, mtime: Some(-86_400) },
            Request::WriteCompareBegin { id: 14, path: "/file".into(), expected_size: 12, size: 34 },
            Request::WriteChunk { id: 12, offset: 0, data: "YWJj".into() },
            Request::WriteCommit { id: 12, progress: false },
            Request::WriteCommit { id: 12, progress: true },
            Request::WriteAbort { id: 13 },
            Request::ContainerBegin { id: 20, inputs: vec![0, 7], options: ContainerOptions::default(), changes: vec![
                ContainerChange::Mkdir { path: "a".into(), parents: true, meta: EntryMeta::default() },
                ContainerChange::Rename { from: "a".into(), to: "b".into() },
                ContainerChange::Delete { path: "b".into() },
                ContainerChange::Copy { from: "c".into(), to: "d".into() },
                ContainerChange::AddFile { path: "f".into(), input: 0, meta: EntryMeta::default() },
                ContainerChange::ReplaceFile { path: "g".into(), input: 0, expected: 1 },
                ContainerChange::SetMeta {
                    path: "h".into(),
                    mtime: Some(-5),
                    mode: Some(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o002 })),
                    hidden: Some(false),
                    recurse: true,
                },
                ContainerChange::SetMeta { path: "i".into(), mtime: None, mode: None, hidden: None, recurse: false },
            ] },
            Request::ContainerBegin {
                id: 22,
                inputs: vec![3],
                options: ContainerOptions { level: Some(level::BEST.into()), comment: Some("backup".into()) },
                changes: vec![
                    ContainerChange::Mkdir { path: "d".into(), parents: false, meta: EntryMeta { mtime: Some(-86_400), mode: Some(0o755), hidden: false } },
                    ContainerChange::AddFile { path: "d/f".into(), input: 0, meta: EntryMeta { mtime: Some(1_700_000_000), mode: None, hidden: true } },
                ],
            },
            Request::ContainerCommit { id: 20 },
            Request::ContainerRead { id: 21, target: 20, offset: 0, length: 10 },
            Request::ContainerAbort { id: 20 },
            Request::RemoveIfRevision { id: 14, path: "/bucket/file".into(), revision: "\"etag\"".into() },
            Request::RemoveEmptyDir { id: 15, path: "/bucket/folder".into() },
            Request::SetMtime { id: 16, path: "/a/dir".into(), mtime: 1_700_000_000 },
            Request::Props { id: 17, path: "/a".into(), names: vec!["b".into()] },
            Request::SetProps {
                id: 18,
                path: "/a".into(),
                names: vec!["b".into(), "c".into()],
                set: vec![
                    ("readonly".into(), PropChange::Set(PropValue::Bool(true))),
                    ("mode".into(), PropChange::Mode(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o002 }))),
                    ("created".into(), PropChange::From("modified".into())),
                ],
                recurse: true,
            },
            Request::Principals { id: 19, path: "/a".into(), kind: "group".into(), prefix: "ww".into() },
            Request::Copy {
                id: 8,
                path: "C:\\a".into(),
                names: vec!["x".into(), "y z".into()],
                dst: "..\\b".into(),
                rename_to: None,
                move_items: false,
            },
            Request::Copy { id: 9, path: "/a".into(), names: vec!["x".into()], dst: "/b".into(), rename_to: Some("w".into()), move_items: true },
        ];
        for r in reqs {
            let line = r.to_line();
            assert!(!line.contains('\n'));
            assert_eq!(Request::from_line(&line).unwrap(), r, "{line}");
        }

    }

    #[test]
    fn mtime_requests_reject_invalid_times() {
        for line in [
            r#"{"id":1,"op":"write_begin","path":"/f","size":0,"mtime":"x"}"#,
            r#"{"id":1,"op":"write_begin","path":"/f","size":0,"mtime":1.5}"#,
            r#"{"id":1,"op":"set_mtime","path":"/d"}"#,
            r#"{"id":1,"op":"set_mtime","path":"/d","mtime":null}"#,
            r#"{"id":1,"op":"set_mtime","mtime":1}"#,
        ] {
            assert!(Request::from_line(line).is_err(), "{line}");
        }
        assert_eq!(
            Request::from_line(r#"{"id":1,"op":"write_begin","path":"/f","size":0,"mtime":null}"#).unwrap(),
            Request::WriteBegin { id: 1, path: "/f".into(), size: 0, revision: None, mtime: None },
        );
    }

    #[test]
    fn shell_messages_reject_invalid_dimensions_and_contexts() {
        for line in [
            r#"{"id":1,"op":"shell_open","path":"/host","cols":80,"rows":0}"#,
            r#"{"id":1,"op":"shell_open","path":"/host","cols":65536,"rows":24}"#,
            r#"{"id":1,"op":"shell_resize","cols":-1,"rows":24}"#,
            r#"{"id":1,"op":"shell_input"}"#,
            r#"{"id":1,"op":"shell_cd"}"#,
        ] { assert!(Request::from_line(line).is_err(), "{line}"); }
        assert!(Response::from_line(r#"{"id":1,"type":"shell_context","path":"/","key":42}"#).is_err());
        assert!(Response::from_line(r#"{"id":1,"type":"shell_cwd"}"#).is_err());
    }

    #[test]
    fn read_messages_reject_missing_or_negative_fields() {
        assert!(Request::from_line(r#"{"id":1,"op":"read","path":"/x","offset":-1,"length":1}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"read","path":"/x","offset":0}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"read","path":"/x","offset":0,"length":0,"revision":42}"#).is_err());
        assert!(Response::from_line(r#"{"id":1,"type":"data","size":-1,"revision":"v","data":""}"#).is_err());
        assert!(Response::from_line(r#"{"id":1,"type":"data","size":1,"data":""}"#).is_err());
    }

    #[test]
    fn write_messages_reject_invalid_fields() {
        assert!(Request::from_line(r#"{"id":1,"op":"write_begin","path":"/x","size":-1}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"write_compare_begin","path":"/x","expected_size":-1,"size":0}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"write_compare_begin","path":"/x","size":0}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[{"op":"mkdir","path":"x"}],"inputs":[]}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[{"op":"unknown"}],"inputs":[]}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[],"inputs":[-1]}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[],"inputs":[],"options":3}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[],"inputs":[],"options":{"level":1}}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[{"op":"add_file","path":"f","input":0,"mtime":"x"}],"inputs":[1]}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"container_begin","changes":[{"op":"mkdir","path":"d","parents":false,"mode":-1}],"inputs":[]}"#).is_err());
        // Without options and metadata: as before.
        let plain = Request::ContainerBegin {
            id: 1,
            inputs: vec![1],
            options: ContainerOptions::default(),
            changes: vec![ContainerChange::AddFile { path: "f".into(), input: 0, meta: EntryMeta::default() }],
        };
        assert_eq!(plain.to_line(), r#"{"id":1,"op":"container_begin","changes":[{"op":"add_file","path":"f","input":0}],"inputs":[1]}"#);
        assert!(Request::from_line(r#"{"id":1,"op":"container_read","target":2,"offset":0,"length":1048577}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"write_begin","path":"/x","size":0,"revision":""}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"write_chunk","offset":-1,"data":"AA=="}"#).is_err());
        assert!(Request::from_line(r#"{"id":1,"op":"remove_if_revision","path":"/x","revision":""}"#).is_err());
        assert!(Response::from_line(r#"{"id":1,"type":"write_ready","offset":-1}"#).is_err());
    }

    #[test]
    fn roots_with_actions() {
        let line = r#"{"id":9,"type":"roots","group":"SFTP","items":[],"actions":[{"id":"new","title":"New connection…"},{"id":"bare"},{"title":"no id"}]}"#;
        let Response::Roots { actions, .. } = Response::from_line(line).unwrap() else { panic!() };
        assert_eq!(actions, [RootAction::new("new", "New connection…"), RootAction::new("bare", "bare")], "an action without an id is left out");
        let Response::Roots { actions, .. } = Response::from_line(r#"{"id":9,"type":"roots","group":"G","items":[]}"#).unwrap() else { panic!() };
        assert!(actions.is_empty(), "none: as before");
        assert!(!Response::Roots { id: 9, group: "G".into(), path: None, items: vec![], actions: vec![] }.to_line().contains("actions"));
        assert_eq!(Request::from_line(r#"{"id":11,"op":"root_action","action":"new"}"#).unwrap(), Request::RootAction { id: 11, action: "new".into() });
        assert!(Request::from_line(r#"{"id":11,"op":"root_action"}"#).is_err());
    }

    #[test]
    fn roots_with_only_a_path() {
        let line = r#"{"id":9,"type":"roots","group":"Places","items":[{"path":"/"},{"name":"no path"},{"path":"/home/me","name":"Home","kind":"home","x":1}]}"#;
        let Response::Roots { group, path, items, .. } = Response::from_line(line).unwrap() else { panic!() };
        assert_eq!(group, "Places");
        assert_eq!(path, None);
        assert_eq!(items, [Root { path: "/".into(), name: "/".into(), label: None, kind: None }, Root::new("/home/me", "Home", root::HOME)]);
        assert_eq!(Request::from_line(r#"{"id":9,"op":"roots"}"#).unwrap(), Request::Roots { id: 9 });
    }

    #[test]
    fn response_roundtrip() {
        let resps = [
            Response::ShellContext { id: 1, path: "/".into(), key: None },
            Response::ShellContext { id: 1, path: "/host/dir".into(), key: Some("opaque-session-key".into()) },
            Response::ShellData { id: 80, data: "aGkN".into() },
            Response::ShellCwd { id: 80, path: "/host/dir".into() },
            Response::Schema {
                id: 50,
                columns: vec![
                    GridColumn { name: "Id".into(), kind: "number".into(), sql: "int".into(), null: false, key: true, sortable: true },
                    GridColumn { name: "Photo".into(), kind: "binary".into(), sql: "varbinary(max)".into(), null: true, key: false, sortable: false },
                ],
                rows_estimate: Some(1_250_000),
                cells: true,
                note: Some("Dirty read".into()),
            },
            Response::Schema { id: 50, columns: vec![], rows_estimate: None, cells: false, note: None },
            Response::RowsStatus { id: 50, read: 11000, complete: false, sorting: true, reopened: false },
            Response::Rows {
                id: 51,
                offset: 2000,
                rows: vec![vec![
                    RowValue::Int(2001),
                    RowValue::Text("Ann".into()),
                    RowValue::Null,
                    RowValue::Bool(true),
                    RowValue::Float(1.5),
                    RowValue::Cut { text: "0x89504E47".into(), len: 48213 },
                ]],
            },
            Response::CellValue { id: 53, text: "long".into(), binary: false, cut: true },
            Response::Hello {
                id: 0,
                info: Box::new(PluginInfo {
                    props: Vec::new(),
                    layouts: vec![Layout {
                        key: "tables".into(),
                        label: "Tables".into(),
                        columns: vec![ColumnDef::new("name", "Name", ColumnType::Name), ColumnDef::new("rows", "Rows", ColumnType::Number)],
                        rows: true,
                        icon: Some("table".into()),
                        folder_icon: None,
                        ordered: false,
                    }, Layout {
                        key: "database".into(),
                        label: "Database".into(),
                        columns: vec![ColumnDef::new("name", "Name", ColumnType::Name)],
                        rows: false,
                        icon: None,
                        folder_icon: Some("database".into()),
                        ordered: true,
                    }],
                    root_item_icon: Some("server".into()),
                    root_columns: vec![
                        ColumnDef::new("name", "Name", ColumnType::Name),
                        ColumnDef { width: Some(80.0), lazy: true, folders: true, ..ColumnDef::new("free", "Free", ColumnType::Size) },
                    ],
                    name: "Local".into(),
                    version: Some("1.4.2".into()),
                    protocol: 1,
                    sep: "\\".into(),
                    home: "C:\\Users".into(),
                    root_name: Some("Drives".into()),
                    root_icon: Some(root_icon::DRIVE.into()),
                    ops: vec![op::MKDIR.into(), op::RENAME.into()],
                    names: NameRules {
                        forbidden: "<>:\"/\\|?*".into(),
                        reserved: vec!["CON".into(), "NUL".into()],
                        no_trailing: ". ".into(),
                        max_len: Some(255),
                        case_sensitive: false,
                    },
                    local: true,
                    container: None,
                    columns: vec![
                        ColumnDef::new("name", "Name", ColumnType::Name),
                        ColumnDef::new("ext", "Ext", ColumnType::Ext),
                        ColumnDef {
                            lazy: true,
                            exts: vec!["dll".into()],
                            width: Some(96.5),
                            ..ColumnDef::new("version", "Version", ColumnType::Version)
                        },
                        ColumnDef { visible: false, sortable: false, ..ColumnDef::new("x", "X", ColumnType::Text) },
                        ColumnDef::new("size", "Size", ColumnType::Size),
                    ],
                    package: None,
                    contribution: None,
                    roles: Vec::new(),
                    actions: Vec::new(),
                }),
            },
            Response::Items { id: 1, items: vec![entry("a\nb", Kind::File), entry("dir", Kind::Dir)] },
            Response::Details {
                id: 2,
                items: vec![DetailItem {
                    name: "a.dll".into(),
                    values: vec![("version".into(), Value::Text("1.2.3.4".into())), ("n".into(), Value::Int(7))],
                }],
            },
            Response::Location { id: 1, path: "C:\\Users".into(), parent: Some("C:\\".into()), layout: None },
            Response::Location { id: 1, path: "/".into(), parent: None, layout: Some("tables".into()) },
            Response::Data { id: 11, size: 3, revision: "\"etag\"".into(), data: "AP8=".into() },
            Response::WriteReady { id: 12, offset: 3 },
            Response::Done { id: 1, path: Some("/".into()), parent: None, name: None },
            Response::Done { id: 1, path: Some("/a".into()), parent: Some("/".into()), name: None },
            Response::Done { id: 4, path: None, parent: None, name: Some("src".into()) },
            Response::Error { id: 4, message: "Already exists".into(), code: Some(code::EXISTS.into()) },
            Response::Progress {
                id: 6,
                done: 3,
                total: Some(120),
                bytes: 4096,
                total_bytes: None,
                current: Some("dir\\f.txt".into()),
                skipped: 1,
                waiting: None,
            },
            Response::Progress {
                id: 6,
                done: 0,
                total: None,
                bytes: 0,
                total_bytes: None,
                current: None,
                skipped: 0,
                waiting: Some("C:\\, D:\\".into()),
            },
            Response::Item { id: 6, name: "a.txt".into(), to: None },
            Response::Item { id: 8, name: "a.txt".into(), to: Some("a (2).txt".into()) },
            Response::Ask {
                id: 8,
                q: 1,
                kind: ask::EXISTS.into(),
                name: "a.txt".into(),
                message: "“a.txt” already exists".into(),
                choices: vec![Choice::new("overwrite", "Overwrite"), Choice::new("skip", "Skip")],
                all: true,
                src: Some(ItemInfo { is_dir: false, size: Some(12), modified: Some(1_700_000_000) }),
                dst: Some(ItemInfo { is_dir: true, size: None, modified: None }),
            },
            Response::Ask {
                id: 6,
                q: 2,
                kind: ask::READONLY.into(),
                name: "dir/f.txt".into(),
                message: "“f.txt” is read-only".into(),
                choices: vec![Choice::new("delete", "Delete"), Choice::new("skip", "Skip")],
                all: true,
                src: None,
                dst: None,
            },
            Response::Error { id: 1, message: "nope".into(), code: None },
            Response::Roots {
                id: 9,
                group: "Drives".into(),
                path: Some(String::new()),
                items: vec![
                    Root { label: Some("Windows".into()), ..Root::new("C:\\", "C:", root::DRIVE) },
                    Root { path: "\\\\nas\\share".into(), name: "share".into(), label: None, kind: None },
                ],
                actions: vec![],
            },
            Response::Roots { id: 9, group: "SFTP".into(), path: Some("/".into()), items: vec![], actions: vec![RootAction::new("new", "New connection…")] },
            Response::Roots { id: 9, group: String::new(), path: None, items: vec![], actions: vec![] },
            Response::Size { id: 10, name: "src".into(), bytes: 81920, files: 12, folders: 3, complete: true, partial: false },
            Response::Size { id: 10, name: "a b".into(), bytes: 0, files: 0, folders: 0, complete: false, partial: false },
            Response::Size { id: 10, name: "c".into(), bytes: 1, files: 1, folders: 0, complete: true, partial: true },
            Response::SubSize { id: 10, path: "/x/src/util".into(), bytes: 4096, files: 2, folders: 0 },
            Response::Props {
                id: 11,
                items: vec![PropItem {
                    name: "a".into(),
                    values: vec![
                        ("readonly".into(), PropValue::Bool(false)),
                        ("mode".into(), PropValue::Int(0o644)),
                        ("owner".into(), PropValue::Principal { id: "501".into(), name: Some("me".into()) }),
                        ("tags".into(), PropValue::Map([("env".to_owned(), "prod".to_owned())].into())),
                        ("x".into(), PropValue::Null),
                    ],
                }],
            },
            Response::Principals { id: 12, items: vec![Principal { id: "33".into(), name: Some("www-data".into()) }] },
            Response::Error { id: 1, message: "Folder not found".into(), code: Some(code::NOT_FOUND.into()) },
        ];
        for r in resps {
            let line = r.to_line();
            assert!(!line.contains('\n'));
            assert_eq!(Response::from_line(&line).unwrap(), r, "{line}");
        }
    }

    #[test]
    fn hello_without_ops_or_names_is_read_only_and_basic() {
        let line = r#"{"id":0,"type":"hello","name":"p","protocol":1,"sep":"\\","home":"C:\\","columns":[]}"#;
        let Response::Hello { info, .. } = Response::from_line(line).unwrap() else { panic!() };
        assert!(info.ops.is_empty() && !info.supports(op::MKDIR));
        assert!(!info.local, "not local unless it says so");
        assert_eq!(info.container, None);
        assert_eq!(info.names, NameRules::basic("\\"));
        // Unknown members of `names` are ignored, missing ones get defaults.
        let line = r#"{"id":0,"type":"hello","sep":"/","ops":["mkdir","fly"],"names":{"case_sensitive":false,"x":1}}"#;
        let Response::Hello { info, .. } = Response::from_line(line).unwrap() else { panic!() };
        assert!(info.supports(op::MKDIR) && !info.supports(op::RENAME));
        assert_eq!(info.names, NameRules { case_sensitive: false, ..NameRules::basic("/") });
    }

    #[test]
    fn root_columns_are_the_top_levels_only() {
        let line = r#"{"id":0,"type":"hello","sep":"/","columns":[{"key":"name","type":"name"},{"key":"size","type":"size"}],"root_columns":[{"key":"name","type":"name"},{"key":"address"}]}"#;
        let Response::Hello { info, .. } = Response::from_line(line).unwrap() else { panic!() };
        let keys = |c: &[ColumnDef]| c.iter().map(|c| c.key.clone()).collect::<Vec<_>>();
        assert_eq!(keys(info.columns_of("")), ["name", "address"]);
        assert_eq!(keys(info.columns_of("/srv")), ["name", "size"]);
        // None declared: the top level shows the folders' columns.
        let line = r#"{"id":0,"type":"hello","sep":"/","columns":[{"key":"name","type":"name"}]}"#;
        let Response::Hello { info, .. } = Response::from_line(line).unwrap() else { panic!() };
        assert!(info.root_columns.is_empty());
        assert_eq!(keys(info.columns_of("")), ["name"]);
    }

    #[test]
    fn layouts_are_the_folders_that_name_them() {
        let line = r#"{"id":0,"type":"hello","sep":"/","columns":[{"key":"name","type":"name"}],
            "root_columns":[{"key":"name","type":"name"},{"key":"server"}],
            "layouts":[{"key":"tables","label":"Tables","columns":[{"key":"name","type":"name"},{"key":"rows","type":"number"}]},
                       {"key":"columns","columns":[{"key":"name","type":"name"},{"key":"type"}]},
                       {"key":"","columns":[{"key":"name","type":"name"}]}]}"#.replace('\n', "");
        let Response::Hello { info, .. } = Response::from_line(&line).unwrap() else { panic!() };
        let keys = |c: &[ColumnDef]| c.iter().map(|c| c.key.clone()).collect::<Vec<_>>();
        // `""` is the top level's and can't be declared as a layout.
        assert_eq!(info.layouts.iter().map(|l| l.key.as_str()).collect::<Vec<_>>(), ["tables", "columns"]);
        assert_eq!(info.layout_label("columns"), "columns");
        assert_eq!(info.layout_label("tables"), "Tables");
        assert_eq!(info.layout_label(TOP_LAYOUT), "Top level");
        assert_eq!(info.layout_at("/db/Sales/Tables", Some("tables")).as_deref(), Some("tables"));
        // A layout it didn't declare: its folders' columns, or the top level's.
        assert_eq!(info.layout_at("/db", Some("views")), None);
        assert_eq!(info.layout_at("", Some("views")).as_deref(), Some(TOP_LAYOUT));
        assert_eq!(info.layout_at("", None).as_deref(), Some(TOP_LAYOUT));
        assert_eq!(keys(info.columns_in(Some("tables")).unwrap()), ["name", "rows"]);
        assert_eq!(keys(info.columns_in(Some(TOP_LAYOUT)).unwrap()), ["name", "server"]);
        assert_eq!(keys(info.columns_in(None).unwrap()), ["name"]);
        assert!(info.columns_in(Some("views")).is_none());
        let line = r#"{"id":3,"type":"location","path":"/db/Sales/Tables","parent":"/db/Sales","layout":"tables"}"#;
        assert_eq!(
            Response::from_line(line).unwrap(),
            Response::Location { id: 3, path: "/db/Sales/Tables".into(), parent: Some("/db/Sales".into()), layout: Some("tables".into()) }
        );
    }

    #[test]
    fn container_create_round_trips_and_matches_longest_extension() {
        let line = r#"{"id":0,"type":"hello","container":{"extensions":["gz","tgz"],"create":{"extensions":["gz","tar.gz","tgz"],"levels":["fast","normal","best"],"one_file":["gz"]}}}"#;
        let response = Response::from_line(line).unwrap();
        assert_eq!(Response::from_line(&response.to_line()).unwrap(), response);
        let Response::Hello { info, .. } = response else { panic!() };
        let create = info.container.unwrap().create.unwrap();
        assert_eq!(create.levels, ["fast", "normal", "best"]);
        assert_eq!(create.one_file, ["gz"]);
        assert_eq!(create.extension_of("backup.TAR.GZ"), Some("tar.gz"));
        assert_eq!(create.extension_of("notes.gz"), Some("gz"));
        assert_eq!(create.extension_of(".gz"), None);
        assert_eq!(create.extension_of("notes.zip"), None);
        assert_eq!(create.extension_of("Žltý.tgz"), Some("tgz"));
        let plain = r#"{"id":0,"type":"hello","container":{"extensions":["rar"]}}"#;
        let Response::Hello { info, .. } = Response::from_line(plain).unwrap() else { panic!() };
        assert_eq!(info.container.unwrap().create, None);
        assert!(Response::from_line(r#"{"id":0,"type":"hello","container":{"extensions":["x"],"create":1}}"#).is_err());
    }

    #[test]
    fn container_rules_round_trip_and_match() {
        let line = r#"{"id":0,"type":"hello","container":{"extensions":["zip","jar"],"signatures":[{"bytes":"504b0304"},{"offset":0,"bytes":"504b0506"}]}}"#;
        let response = Response::from_line(line).unwrap();
        assert_eq!(Response::from_line(&response.to_line()).unwrap(), response);
        assert!(!response.to_line().contains("\"offset\""));
        let Response::Hello { info, .. } = response else { panic!() };
        let rules = info.container.unwrap();
        assert!(rules.matches_name("thing.JAR"));
        assert!(!rules.matches_name("thing.jar.txt"));
        assert!(rules.matches_content(b"PK\x03\x04"));
        assert!(rules.matches_content(b"PK\x05\x06"));
        assert!(!rules.matches_content(b"PK\x03"));
    }

    #[test]
    fn container_signatures_round_trip_and_respect_offsets_and_limits() {
        let line = r#"{"id":0,"type":"hello","container":{"extensions":[],"signatures":[{"bytes":"aabb"},{"offset":257,"bytes":"757374617200"}]}}"#;
        let response = Response::from_line(line).unwrap();
        assert_eq!(Response::from_line(&response.to_line()).unwrap(), response);
        assert!(response.to_line().contains("\"offset\":257"));
        let Response::Hello { info, .. } = response else { panic!() };
        let mut rules = info.container.unwrap();
        assert!(rules.is_valid());
        assert!(rules.matches_content(&[0xaa, 0xbb]));
        rules.signatures.remove(0);
        assert!(rules.is_valid());
        let mut data = vec![0; 263];
        data[257..].copy_from_slice(b"ustar\0");
        assert!(rules.matches_content(&data));
        assert!(!rules.matches_content(&data[..262]));
        data[257] = 0;
        data[256] = b'u';
        assert!(!rules.matches_content(&data));
        rules.signatures[0].offset = 4091;
        assert!(!rules.is_valid());
        rules.signatures[0].offset = 4090;
        assert!(rules.is_valid());
        let mut boundary = vec![0; MAX_CONTAINER_PROBE_BYTES];
        boundary[4090..].copy_from_slice(b"ustar\0");
        assert!(rules.matches_content(&boundary));
        assert!(!rules.matches_content(&boundary[..4095]));
        rules.signatures[0].bytes = "xyz".into();
        assert!(!rules.is_valid());
        rules.signatures[0].bytes.clear();
        assert!(!rules.is_valid());
    }

    #[test]
    fn container_signatures_reject_invalid_wire_values() {
        for signatures in [
            "null",
            r#"[{"offset":-1,"bytes":"00"}]"#,
            r#"[{"offset":65536,"bytes":"00"}]"#,
            r#"[{"offset":null,"bytes":"00"}]"#,
            r#"[{"offset":1}]"#,
            r#"["not an object"]"#,
        ] {
            let line = format!(r#"{{"id":0,"type":"hello","container":{{"signatures":{signatures}}}}}"#);
            assert!(Response::from_line(&line).is_err(), "{line}");
        }
    }

    fn windows_rules() -> NameRules {
        NameRules {
            forbidden: "<>:\"/\\|?*".into(),
            reserved: vec!["CON".into(), "COM1".into()],
            no_trailing: ". ".into(),
            max_len: Some(10),
            case_sensitive: false,
        }
    }

    #[test]
    fn name_rules() {
        let w = windows_rules();
        assert_eq!(w.check("report.pdf"), Ok(()));
        assert_eq!(w.check(".gitignore"), Ok(()));
        assert_eq!(w.check(" lead"), Ok(()), "leading spaces are allowed");
        assert_eq!(w.check(""), Err("Type a name".into()));
        assert!(w.check("..").is_err() && w.check(".").is_err());
        assert_eq!(w.check("a?b"), Err("Names can't contain any of < > : \" / \\ | ? *".into()));
        assert_eq!(w.check("tab\there"), Err("Names can't contain control characters".into()));
        assert_eq!(w.check("end."), Err("Names can't end with a dot or a space".into()));
        assert!(w.check("end ").is_err());
        assert_eq!(w.check("con"), Err("“CON” is a reserved name".into()));
        assert!(w.check("Con.txt").is_err() && w.check("com1 .log").is_err());
        assert_eq!(w.check("console"), Ok(()));
        assert_eq!(w.check("12345678901"), Err("Names can be at most 10 characters long".into()));
        assert_eq!(w.check("čučoriedka"), Ok(()), "length counts characters, not bytes");

        let u = NameRules::basic("/");
        assert_eq!(u.check("a\\b?.txt "), Ok(()));
        assert_eq!(u.check("a/b"), Err("Names can't contain /".into()));
        assert!(u.same_name("a", "a") && !u.same_name("a", "A"));
        assert!(w.same_name("Čaj", "čaj"));
    }

    #[test]
    fn name_components_for_nested_folders() {
        let w = windows_rules();
        assert_eq!(w.components("a\\b/c\\", "\\"), Ok(vec!["a", "b", "c"]));
        assert_eq!(w.components("//a//", "\\"), Ok(vec!["a"]));
        assert_eq!(w.components("/", "\\"), Err("Type a name".into()));
        assert!(w.components("a/b./c", "\\").is_err());
        assert!(w.components("a/../c", "\\").is_err());
        let u = NameRules::basic("/");
        assert_eq!(u.components("x\\y/z", "/"), Ok(vec!["x\\y", "z"]), "backslash is a normal character on Unix");
    }

    #[test]
    fn trailing_nulls_are_not_sent() {
        let e = Entry {
            name: "d".into(),
            kind: Kind::Dir,
            hidden: false,
            link: false,
            values: vec![Value::Null, Value::Int(5), Value::Null],
        };
        let mut s = String::new();
        e.write_json(&mut s);
        assert_eq!(s, r#"{"n":"d","k":"d","v":[null,5]}"#);
        let back = Entry::from_json(&json::parse(&s).unwrap()).unwrap();
        assert_eq!(back.value(1), &Value::Int(5));
        assert_eq!(back.value(2), &Value::Null, "missing values read as null");
    }

    #[test]
    fn value_slots_skip_derived_and_lazy_columns() {
        let info = PluginInfo {
            props: Vec::new(),
            layouts: Vec::new(),
            root_item_icon: None,
            root_columns: Vec::new(),
            name: "p".into(),
            version: None,
            protocol: 1,
            sep: "/".into(),
            home: "/".into(),
            root_name: None,
            root_icon: None,
            ops: Vec::new(),
            names: NameRules::basic("/"),
            local: false,
            container: None,
            columns: vec![
                ColumnDef::new("name", "Name", ColumnType::Name),
                ColumnDef::new("ext", "Ext", ColumnType::Ext),
                ColumnDef { lazy: true, ..ColumnDef::new("version", "Version", ColumnType::Version) },
                ColumnDef::new("size", "Size", ColumnType::Size),
                ColumnDef::new("modified", "Modified", ColumnType::DateTime),
            ],
            package: None,
            contribution: None,
            roles: Vec::new(),
            actions: Vec::new(),
        };
        assert_eq!(info.value_slots(), vec![None, None, None, Some(0), Some(1)]);
    }

    #[test]
    fn column_applies() {
        let f = ColumnDef { lazy: true, exts: vec!["dll".into(), "exe".into()], ..ColumnDef::new("v", "V", ColumnType::Version) };
        assert!(f.applies_to("KERNEL32.DLL"));
        assert!(f.applies_to("a.b.exe"));
        assert!(!f.applies_to("dll"));
        assert!(!f.applies_to(".dll"));
        assert!(!f.applies_to("a.txt"));
        assert!(!f.applies_to_item("x.dll", true), "folders: only if it says so");
        let g = ColumnDef { folders: true, ..f };
        assert!(g.applies_to_item("C:\\", true) && g.applies_to_item("a.exe", false));
    }
}
