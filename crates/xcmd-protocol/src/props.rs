//! Properties: what a plugin knows about an item beyond its columns
//! (attributes, permissions, owner, times, S3 headers…), and how they are
//! changed.
//!
//! As with columns, **the plugin declares which properties exist** (in
//! `hello`, as `props`), and xcmd lays out its Properties window from the
//! declarations. Values come with the `props` request; changes go out with
//! `set_props`, which holds only what the user changed and, for Unix modes
//! and maps, expresses it relative to each item's own value so that a mixed
//! selection keeps what wasn't touched.

use std::collections::BTreeMap;

use crate::json::{write_string, Json};
use crate::{Choice, Kind};

/// Tabs of the Properties window. A plugin may use any other word too.
pub mod group {
    pub const GENERAL: &str = "general";
    pub const ATTRIBUTES: &str = "attributes";
    pub const PERMISSIONS: &str = "permissions";
    pub const TIMES: &str = "times";
}

/// What a property holds, which decides how it is shown and edited.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PropType {
    Text,
    Number,
    /// Bytes.
    Size,
    /// Seconds since the Unix epoch (may have a fraction).
    DateTime,
    /// A yes/no attribute: a checkbox, tri-state for a mixed selection.
    Flag,
    /// One of the declaration's `choices`.
    Choice,
    /// The 12 Unix permission bits (`0o7777`).
    Mode,
    /// A user or group: `{"id":"501","name":"me"}`.
    Principal,
    /// String keys to string values (S3 metadata, tags).
    Map,
    /// A type this version doesn't know: shown read-only as text.
    Other(String),
}

impl PropType {
    pub fn as_str(&self) -> &str {
        match self {
            PropType::Text => "text",
            PropType::Number => "number",
            PropType::Size => "size",
            PropType::DateTime => "datetime",
            PropType::Flag => "flag",
            PropType::Choice => "choice",
            PropType::Mode => "mode",
            PropType::Principal => "principal",
            PropType::Map => "map",
            PropType::Other(s) => s,
        }
    }

    pub fn parse(s: &str) -> PropType {
        match s {
            "text" => PropType::Text,
            "number" => PropType::Number,
            "size" => PropType::Size,
            "datetime" => PropType::DateTime,
            "flag" => PropType::Flag,
            "choice" => PropType::Choice,
            "mode" => PropType::Mode,
            "principal" => PropType::Principal,
            "map" => PropType::Map,
            other => PropType::Other(other.to_owned()),
        }
    }

    /// Unknown types are never editable.
    pub fn is_known(&self) -> bool {
        !matches!(self, PropType::Other(_))
    }
}

/// One property as declared in `hello`.
#[derive(Debug, Clone, PartialEq)]
pub struct PropDecl {
    pub key: String,
    pub label: String,
    pub kind: PropType,
    /// The tab it goes on (see [`group`]).
    pub group: String,
    /// Can be changed with `set_props`.
    pub edit: bool,
    /// Can be applied to everything inside a folder.
    pub recurse: bool,
    /// Which items have it; empty: files and folders.
    pub kinds: Vec<Kind>,
    /// For [`PropType::Choice`].
    pub choices: Vec<Choice>,
    /// One line shown under the field.
    pub hint: Option<String>,
    /// Changing it can't be undone, or costs a request per item: xcmd always
    /// asks first, showing this text with the item count.
    pub confirm: Option<String>,
}

impl PropDecl {
    pub fn new(key: &str, label: &str, kind: PropType, group: &str) -> Self {
        PropDecl {
            key: key.into(),
            label: label.into(),
            kind,
            group: group.into(),
            edit: false,
            recurse: false,
            kinds: Vec::new(),
            choices: Vec::new(),
            hint: None,
            confirm: None,
        }
    }

    /// Editable.
    pub fn edit(mut self) -> Self {
        self.edit = true;
        self
    }

    /// Editable and can be applied recursively.
    pub fn recurse(mut self) -> Self {
        self.edit = true;
        self.recurse = true;
        self
    }

    /// Only items of this kind have it.
    pub fn only(mut self, kind: Kind) -> Self {
        self.kinds = vec![kind];
        self
    }

    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn confirm(mut self, text: &str) -> Self {
        self.confirm = Some(text.into());
        self
    }

    pub fn choices(mut self, choices: &[(&str, &str)]) -> Self {
        self.choices = choices.iter().map(|(k, l)| Choice::new(k, l)).collect();
        self
    }

    /// Does an item of this kind have it?
    pub fn applies_to(&self, kind: Kind) -> bool {
        self.kinds.is_empty() || self.kinds.contains(&kind)
    }

    /// Can it be changed (declared editable, and of a type xcmd knows)?
    pub fn editable(&self) -> bool {
        self.edit && self.kind.is_known()
    }

    pub(crate) fn write_json(&self, out: &mut String) {
        out.push_str("{\"key\":");
        write_string(out, &self.key);
        out.push_str(",\"label\":");
        write_string(out, &self.label);
        out.push_str(",\"type\":");
        write_string(out, self.kind.as_str());
        out.push_str(",\"group\":");
        write_string(out, &self.group);
        if self.edit {
            out.push_str(",\"edit\":true");
        }
        if self.recurse {
            out.push_str(",\"recurse\":true");
        }
        if !self.kinds.is_empty() {
            out.push_str(",\"kinds\":[");
            for (i, k) in self.kinds.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(if *k == Kind::Dir { "\"d\"" } else { "\"f\"" });
            }
            out.push(']');
        }
        if !self.choices.is_empty() {
            out.push_str(",\"choices\":[");
            for (i, c) in self.choices.iter().enumerate() {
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
        }
        if let Some(h) = &self.hint {
            out.push_str(",\"hint\":");
            write_string(out, h);
        }
        if let Some(c) = &self.confirm {
            out.push_str(",\"confirm\":");
            write_string(out, c);
        }
        out.push('}');
    }

    pub(crate) fn from_json(v: &Json) -> Option<PropDecl> {
        let key = v.get("key")?.as_str()?.to_owned();
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        let flag = |k: &str| v.get(k).and_then(Json::as_bool).unwrap_or(false);
        Some(PropDecl {
            label: s("label").unwrap_or_else(|| key.clone()),
            kind: PropType::parse(&s("type").unwrap_or_else(|| "text".into())),
            group: s("group").filter(|g| !g.is_empty()).unwrap_or_else(|| group::GENERAL.into()),
            edit: flag("edit"),
            recurse: flag("recurse"),
            kinds: v
                .get("kinds")
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .filter_map(|k| match k.as_str() {
                    Some("d") => Some(Kind::Dir),
                    Some("f") => Some(Kind::File),
                    _ => None,
                })
                .collect(),
            choices: v
                .get("choices")
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .filter_map(|c| {
                    let k = c.get("key")?.as_str()?;
                    Some(Choice::new(k, c.get("label").and_then(Json::as_str).unwrap_or(k)))
                })
                .collect(),
            hint: s("hint"),
            confirm: s("confirm"),
            key,
        })
    }
}

/// A property's value.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum PropValue {
    /// Applies to the item, but the value is unknown.
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Principal { id: String, name: Option<String> },
    Map(BTreeMap<String, String>),
}

impl PropValue {
    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            PropValue::Bool(b) => Some(b),
            PropValue::Int(i) => Some(i != 0),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            PropValue::Int(i) => Some(i),
            PropValue::Float(f) if f.is_finite() => Some(f.floor() as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            PropValue::Int(i) => Some(i as f64),
            PropValue::Float(f) => Some(f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            PropValue::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn from_json(v: &Json) -> PropValue {
        match v {
            Json::Null | Json::Arr(_) => PropValue::Null,
            Json::Bool(b) => PropValue::Bool(*b),
            Json::Int(i) => PropValue::Int(*i),
            Json::Float(f) => PropValue::Float(*f),
            Json::Str(s) => PropValue::Text(s.clone()),
            Json::Obj(pairs) => match v.get("id") {
                Some(id) => PropValue::Principal {
                    id: match id {
                        Json::Str(s) => s.clone(),
                        other => other.to_string(),
                    },
                    name: v.get("name").and_then(Json::as_str).map(str::to_owned),
                },
                None => PropValue::Map(
                    pairs.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect(),
                ),
            },
        }
    }

    pub fn write_json(&self, out: &mut String) {
        match self {
            PropValue::Null => out.push_str("null"),
            PropValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            PropValue::Int(i) => out.push_str(&i.to_string()),
            PropValue::Float(f) => Json::Float(*f).write_to(out),
            PropValue::Text(s) => write_string(out, s),
            PropValue::Principal { id, name } => {
                out.push_str("{\"id\":");
                write_string(out, id);
                if let Some(n) = name {
                    out.push_str(",\"name\":");
                    write_string(out, n);
                }
                out.push('}');
            }
            PropValue::Map(m) => write_map(out, m),
        }
    }
}

// Values are compared as data; a NaN never comes from a plugin's JSON.
impl Eq for PropValue {}

fn write_map(out: &mut String, m: &BTreeMap<String, String>) {
    out.push('{');
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, k);
        out.push(':');
        write_string(out, v);
    }
    out.push('}');
}

/// The values of one item, answer to `props` (and sent by `set_props` for
/// each named item it has finished, with its new values).
#[derive(Debug, Clone, PartialEq)]
pub struct PropItem {
    pub name: String,
    /// A property missing here doesn't apply to the item.
    pub values: Vec<(String, PropValue)>,
}

impl PropItem {
    pub fn get(&self, key: &str) -> Option<&PropValue> {
        self.values.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

/// The permission bits a mode change may touch.
pub const MODE_BITS: u32 = 0o7777;

/// A change of a Unix mode, for files or for folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeOp {
    /// Set exactly (`chmod 644`).
    Set(u32),
    /// Add and remove bits, keep the rest (`chmod u+x,o-w`).
    Change { add: u32, remove: u32 },
}

impl ModeOp {
    pub fn apply(self, old: u32) -> u32 {
        match self {
            ModeOp::Set(m) => (old & !MODE_BITS) | (m & MODE_BITS),
            ModeOp::Change { add, remove } => (old & !(remove & MODE_BITS)) | (add & MODE_BITS),
        }
    }

    pub fn is_noop(self) -> bool {
        matches!(self, ModeOp::Change { add: 0, remove: 0 })
    }

    fn write_json(self, out: &mut String) {
        match self {
            ModeOp::Set(m) => out.push_str(&format!("{{\"value\":{m}}}")),
            ModeOp::Change { add, remove } => out.push_str(&format!("{{\"add\":{add},\"remove\":{remove}}}")),
        }
    }

    fn from_json(v: &Json) -> Option<ModeOp> {
        if let Some(m) = v.get("value") {
            return Some(ModeOp::Set(m.as_u64()? as u32 & MODE_BITS));
        }
        let bits = |k: &str| v.get(k).map_or(Some(0), |b| b.as_u64().map(|b| b as u32 & MODE_BITS));
        Some(ModeOp::Change { add: bits("add")?, remove: bits("remove")? })
    }
}

/// A mode change: the same for files and folders, or split; `x_only` is
/// `chmod X`: execute bits are added to folders, and to files that already
/// have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub files: ModeOp,
    pub dirs: ModeOp,
    pub x_only: bool,
}

impl ModeChange {
    pub fn same(op: ModeOp) -> Self {
        ModeChange { files: op, dirs: op, x_only: false }
    }

    /// The new mode of an item whose mode is `old`.
    pub fn apply(&self, old: u32, is_dir: bool) -> u32 {
        if is_dir {
            return self.dirs.apply(old);
        }
        let new = self.files.apply(old);
        if self.x_only && old & 0o111 == 0 {
            new & !0o111
        } else {
            new
        }
    }
}

/// One change in `set_props`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropChange {
    /// A new value (flags, text, numbers, choices, dates, principals).
    Set(PropValue),
    /// A Unix mode.
    Mode(ModeChange),
    /// Entries to put and keys to remove; other entries stay.
    Map { put: BTreeMap<String, String>, remove: Vec<String> },
    /// Each item gets its own value of this other property (`datetime`).
    From(String),
}

impl PropChange {
    pub fn write_json(&self, out: &mut String) {
        match self {
            PropChange::Set(PropValue::Map(m)) => {
                out.push_str("{\"put\":");
                write_map(out, m);
                out.push_str(",\"remove\":[]}");
            }
            PropChange::Set(v) => v.write_json(out),
            PropChange::Mode(m) if m.files == m.dirs && !m.x_only => m.files.write_json(out),
            PropChange::Mode(m) => {
                out.push_str("{\"files\":");
                m.files.write_json(out);
                out.push_str(",\"dirs\":");
                m.dirs.write_json(out);
                out.push_str(if m.x_only { ",\"x_only\":true}" } else { ",\"x_only\":false}" });
            }
            PropChange::Map { put, remove } => {
                out.push_str("{\"put\":");
                write_map(out, put);
                out.push_str(",\"remove\":[");
                for (i, k) in remove.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                }
                out.push_str("]}");
            }
            PropChange::From(key) => {
                out.push_str("{\"from\":");
                write_string(out, key);
                out.push('}');
            }
        }
    }

    /// Reads a change. Objects are told apart by their members: `from`,
    /// `id` (a principal), `put` or an array `remove` (a map), and `value`,
    /// `add`, `remove`, `files` or `dirs` (a mode).
    pub fn from_json(v: &Json) -> Result<PropChange, String> {
        if v.as_object().is_none() {
            return Ok(PropChange::Set(PropValue::from_json(v)));
        }
        if let Some(from) = v.get("from") {
            return Ok(PropChange::From(from.as_str().ok_or("invalid \"from\"")?.to_owned()));
        }
        if v.get("id").is_some() {
            return Ok(PropChange::Set(PropValue::from_json(v)));
        }
        if v.get("put").is_some() || v.get("remove").and_then(Json::as_array).is_some() {
            let put = match v.get("put") {
                None | Some(Json::Null) => BTreeMap::new(),
                Some(p) => match PropValue::from_json(p) {
                    PropValue::Map(m) => m,
                    _ => return Err("invalid \"put\"".into()),
                },
            };
            let remove = v
                .get("remove")
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .filter_map(|k| k.as_str().map(str::to_owned))
                .collect();
            return Ok(PropChange::Map { put, remove });
        }
        if v.get("files").is_some() || v.get("dirs").is_some() {
            let op = |k: &str| match v.get(k) {
                None => Some(ModeOp::Change { add: 0, remove: 0 }),
                Some(o) => ModeOp::from_json(o),
            };
            return Ok(PropChange::Mode(ModeChange {
                files: op("files").ok_or("invalid mode change")?,
                dirs: op("dirs").ok_or("invalid mode change")?,
                x_only: v.get("x_only").and_then(Json::as_bool).unwrap_or(false),
            }));
        }
        if v.get("value").is_some() || v.get("add").is_some() || v.get("remove").is_some() {
            return Ok(PropChange::Mode(ModeChange::same(ModeOp::from_json(v).ok_or("invalid mode change")?)));
        }
        Err("unknown property change".into())
    }
}

/// A user or group, answer to `principals`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub id: String,
    pub name: Option<String>,
}

pub(crate) fn write_items(out: &mut String, items: &[PropItem]) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"n\":");
        write_string(out, &item.name);
        out.push_str(",\"v\":{");
        for (j, (k, v)) in item.values.iter().enumerate() {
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

pub(crate) fn read_items(v: Option<&Json>) -> Vec<PropItem> {
    v.and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|d| {
            Some(PropItem {
                name: d.get("n")?.as_str()?.to_owned(),
                values: d
                    .get("v")
                    .and_then(Json::as_object)
                    .unwrap_or_default()
                    .iter()
                    .map(|(k, v)| (k.clone(), PropValue::from_json(v)))
                    .collect(),
            })
        })
        .collect()
}

pub(crate) fn write_changes(out: &mut String, set: &[(String, PropChange)]) {
    out.push('{');
    for (i, (k, c)) in set.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, k);
        out.push(':');
        c.write_json(out);
    }
    out.push('}');
}

pub(crate) fn read_changes(v: Option<&Json>) -> Result<Vec<(String, PropChange)>, String> {
    v.and_then(Json::as_object)
        .ok_or("missing \"set\"")?
        .iter()
        .map(|(k, c)| Ok((k.clone(), PropChange::from_json(c)?)))
        .collect()
}

/// `rwxr-xr-x` for a mode (with `s`/`S`, `t`/`T` for the special bits).
pub fn mode_text(mode: u32) -> String {
    let mut s = String::with_capacity(9);
    let who = [(0o400, 0o200, 0o100, 0o4000, 's'), (0o040, 0o020, 0o010, 0o2000, 's'), (0o004, 0o002, 0o001, 0o1000, 't')];
    for (r, w, x, special, c) in who {
        s.push(if mode & r != 0 { 'r' } else { '-' });
        s.push(if mode & w != 0 { 'w' } else { '-' });
        s.push(match (mode & x != 0, mode & special != 0) {
            (true, true) => c,
            (false, true) => c.to_ascii_uppercase(),
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn round(c: &PropChange) -> PropChange {
        let mut s = String::new();
        c.write_json(&mut s);
        PropChange::from_json(&json::parse(&s).unwrap()).unwrap()
    }

    #[test]
    fn changes_round_trip() {
        let mut put = BTreeMap::new();
        put.insert("env".to_owned(), "prod".to_owned());
        for c in [
            PropChange::Set(PropValue::Bool(true)),
            PropChange::Set(PropValue::Text("text/html".into())),
            PropChange::Set(PropValue::Int(1_700_000_000)),
            PropChange::Set(PropValue::Float(1.5)),
            PropChange::Set(PropValue::Principal { id: "33".into(), name: None }),
            PropChange::Mode(ModeChange::same(ModeOp::Set(0o644))),
            PropChange::Mode(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o002 })),
            PropChange::Mode(ModeChange {
                files: ModeOp::Change { add: 0, remove: 0o022 },
                dirs: ModeOp::Set(0o755),
                x_only: true,
            }),
            PropChange::Map { put, remove: vec!["old".into()] },
            PropChange::Map { put: BTreeMap::new(), remove: vec![] },
            PropChange::From("modified".into()),
        ] {
            assert_eq!(round(&c), c);
        }
    }

    #[test]
    fn mode_changes() {
        let c = ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o002 });
        assert_eq!(c.apply(0o100666, false), 0o100764);
        let set = ModeChange::same(ModeOp::Set(0o644));
        assert_eq!(set.apply(0o104777, false), 0o100644);
        let x = ModeChange { files: ModeOp::Change { add: 0o111, remove: 0 }, dirs: ModeOp::Change { add: 0o111, remove: 0 }, x_only: true };
        assert_eq!(x.apply(0o644, false), 0o644);
        assert_eq!(x.apply(0o744, false), 0o755);
        assert_eq!(x.apply(0o644, true), 0o755);
        assert_eq!(mode_text(0o755), "rwxr-xr-x");
        assert_eq!(mode_text(0o4644), "rwSr--r--");
        assert_eq!(mode_text(0o1777), "rwxrwxrwt");
    }

    #[test]
    fn decls_round_trip() {
        let d = PropDecl::new("storage", "Storage class", PropType::Choice, "s3")
            .recurse()
            .only(Kind::File)
            .choices(&[("STANDARD", "Standard"), ("GLACIER", "Glacier")])
            .hint("Glacier needs a restore")
            .confirm("Copied onto itself");
        let mut s = String::new();
        d.write_json(&mut s);
        assert_eq!(PropDecl::from_json(&json::parse(&s).unwrap()).unwrap(), d);
        let unknown = PropDecl::from_json(&json::parse(r#"{"key":"x","type":"acl","edit":true}"#).unwrap()).unwrap();
        assert!(!unknown.editable());
        assert_eq!(unknown.group, group::GENERAL);
    }
}
