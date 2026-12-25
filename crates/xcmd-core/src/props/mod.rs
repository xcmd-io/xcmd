//! Properties (Alt+Enter): the values of the selected items, merged into
//! one value or *mixed* per property, the user's edits, what they will do
//! (said in words before Apply), and how to undo them.
//!
//! Edits are **relative**: a flag ticked on items whose flags differ
//! changes only that flag, a permission box ticked adds that bit and
//! leaves the others of each item as they are, and an untouched mixed
//! value stays each item's own. See [`Selection::changes`].

pub mod mode;

use std::collections::BTreeMap;

use xcmd_protocol::{Kind, ModeChange, ModeOp, PropChange, PropDecl, PropItem, PropType, PropValue};

/// Requests that undo a change: (names, changes) for each group of items
/// that had the same values.
pub type UndoGroups = Vec<(Vec<String>, Vec<(String, PropChange)>)>;

/// One selected item and what is known of its properties.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub name: String,
    pub kind: Kind,
    pub values: BTreeMap<String, PropValue>,
}

/// A property's value across the selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Merged<'a> {
    /// No selected item has it.
    Absent,
    /// The same for all items that have it.
    Same(&'a PropValue),
    /// Different between items.
    Mixed,
}

/// An edit of one property.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// A new value: flags, text, numbers, choices, dates, owners (a
    /// [`PropValue::Text`] owner is a name or a number the plugin resolves).
    Value(PropValue),
    /// A date: each item's own value of this other date (as it was before
    /// the change).
    From(String),
    /// A date: the moment the change is applied, the same second for every
    /// date set to it.
    Now,
    /// Permission bits to add and to remove (the grid, or `u+x,o-w`).
    ModeBits { add: u32, remove: u32 },
    /// Exact modes for files and folders (`644`, and `755` for folders);
    /// `x_only`: execute only for folders and files that had it (`chmod X`).
    ModeExact { files: u32, dirs: u32, x_only: bool },
    /// Entries to put and keys to remove (S3 metadata, tags).
    Map { put: BTreeMap<String, String>, remove: Vec<String> },
}

/// The selected items' properties and the user's edits.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub decls: Vec<PropDecl>,
    pub items: Vec<Item>,
    /// The edits, by property key, in the order made.
    pub edits: Vec<(String, Edit)>,
}

impl Selection {
    pub fn new(decls: Vec<PropDecl>, items: impl IntoIterator<Item = (String, Kind)>) -> Self {
        Selection {
            decls,
            items: items.into_iter().map(|(name, kind)| Item { name, kind, values: BTreeMap::new() }).collect(),
            edits: Vec::new(),
        }
    }

    /// Values from a `props` answer: they complete (or replace) what is
    /// known of the item.
    pub fn got(&mut self, item: PropItem) {
        if let Some(it) = self.items.iter_mut().find(|i| i.name == item.name) {
            it.values.extend(item.values);
        }
    }

    pub fn decl(&self, key: &str) -> Option<&PropDecl> {
        self.decls.iter().find(|d| d.key == key)
    }

    /// Files and folders selected.
    pub fn counts(&self) -> (usize, usize) {
        let dirs = self.items.iter().filter(|i| i.kind == Kind::Dir).count();
        (self.items.len() - dirs, dirs)
    }

    /// The items property `key` applies to (by its declaration's kinds).
    fn applicable(&self, key: &str) -> impl Iterator<Item = &Item> {
        let decl = self.decl(key).cloned();
        self.items.iter().filter(move |i| decl.as_ref().is_none_or(|d| d.applies_to(i.kind)))
    }

    /// Property `key` across the items that have a value for it.
    pub fn merged(&self, key: &str) -> Merged<'_> {
        let mut seen: Option<&PropValue> = None;
        for item in self.applicable(key) {
            let Some(v) = item.values.get(key) else { continue };
            match seen {
                None => seen = Some(v),
                Some(s) if !same(s, v) => return Merged::Mixed,
                Some(_) => {}
            }
        }
        seen.map_or(Merged::Absent, Merged::Same)
    }

    /// For mode bit `bit`: Some(set) when the same on every item with a
    /// mode, None when it differs (or no item has a mode).
    pub fn mode_bit(&self, bit: u32) -> Option<bool> {
        let mut seen = None;
        for item in &self.items {
            let Some(m) = item.values.get("mode").and_then(PropValue::as_i64) else { continue };
            let on = m as u32 & bit != 0;
            match seen {
                None => seen = Some(on),
                Some(s) if s != on => return None,
                Some(_) => {}
            }
        }
        seen
    }

    /// Does any item show property `key`?
    pub fn shows(&self, key: &str) -> bool {
        !matches!(self.merged(key), Merged::Absent)
    }

    pub fn edit(&self, key: &str) -> Option<&Edit> {
        self.edits.iter().find(|(k, _)| k == key).map(|(_, e)| e)
    }

    /// Sets (or, with None, drops) the edit of `key`.
    pub fn set_edit(&mut self, key: &str, edit: Option<Edit>) {
        match (self.edits.iter().position(|(k, _)| k == key), edit) {
            (Some(i), Some(e)) => self.edits[i].1 = e,
            (Some(i), None) => {
                self.edits.remove(i);
            }
            (None, Some(e)) => self.edits.push((key.to_owned(), e)),
            (None, None) => {}
        }
    }

    /// Is any edit of a property that can be applied inside folders?
    pub fn any_recursive(&self) -> bool {
        self.edits.iter().any(|(k, _)| self.decl(k).is_some_and(|d| d.recurse))
    }

    /// Edits that change nothing are left out: a flag set to what every
    /// item already has, a mode change adding bits all items have…
    fn effective(&self) -> Vec<(&str, &Edit)> {
        self.edits
            .iter()
            .filter(|(k, e)| match e {
                Edit::Value(v) => !matches!(self.merged(k), Merged::Same(s) if same(s, v)),
                Edit::ModeBits { add, remove } => self.items.iter().any(|i| {
                    i.values.get("mode").and_then(PropValue::as_i64).is_some_and(|m| {
                        let m = m as u32;
                        (m & !remove) | add != m
                    })
                }),
                Edit::Map { put, remove } => !put.is_empty() || !remove.is_empty(),
                _ => true,
            })
            .map(|(k, e)| (k.as_str(), e))
            .collect()
    }

    /// The `set_props` changes for the edits (nothing that changes nothing).
    /// With `recurse`, an exact mode applies to what is inside too; else
    /// only to the named items.
    pub fn changes(&self) -> Vec<(String, PropChange)> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        self.effective()
            .into_iter()
            .map(|(k, e)| {
                let c = match e {
                    Edit::Value(v) => PropChange::Set(v.clone()),
                    Edit::From(other) => PropChange::From(other.clone()),
                    Edit::Now => PropChange::Set(PropValue::Int(now)),
                    Edit::ModeBits { add, remove } => {
                        PropChange::Mode(ModeChange::same(ModeOp::Change { add: *add, remove: *remove }))
                    }
                    Edit::ModeExact { files, dirs, x_only } => PropChange::Mode(ModeChange {
                        files: ModeOp::Set(*files),
                        dirs: ModeOp::Set(*dirs),
                        x_only: *x_only,
                    }),
                    Edit::Map { put, remove } => PropChange::Map { put: put.clone(), remove: remove.clone() },
                };
                (k.to_owned(), c)
            })
            .collect()
    }

    /// Does applying change anything?
    pub fn has_changes(&self) -> bool {
        !self.effective().is_empty()
    }

    /// Does applying need a confirmation: inside folders, or a property
    /// that says so (S3's copy onto itself)? Returns the plugin's texts.
    pub fn confirm_texts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (k, _) in self.effective() {
            if let Some(t) = self.decl(k).and_then(|d| d.confirm.clone()) {
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// What Apply will do, in words: "Read-only on, Hidden off; Permissions
    /// u+x,o-w".
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (k, e) in self.effective() {
            let label = self.decl(k).map_or(k, |d| d.label.as_str());
            parts.push(match e {
                Edit::Value(PropValue::Bool(b)) => format!("{label} {}", if *b { "on" } else { "off" }),
                Edit::Value(PropValue::Principal { name: Some(n), .. }) => format!("{label} {n}"),
                Edit::Value(PropValue::Principal { id, .. }) => format!("{label} {id}"),
                Edit::Value(PropValue::Text(t)) if self.decl(k).is_some_and(|d| d.kind == PropType::Choice) => {
                    let shown = self
                        .decl(k)
                        .and_then(|d| d.choices.iter().find(|c| c.key == *t))
                        .map_or(t.as_str(), |c| c.label.as_str());
                    format!("{label} {shown}")
                }
                Edit::Value(PropValue::Text(t)) if t.is_empty() => format!("{label} cleared"),
                Edit::Value(PropValue::Text(t)) => format!("{label} “{t}”"),
                Edit::Value(PropValue::Int(_) | PropValue::Float(_)) => format!("{label} set"),
                Edit::Value(_) => format!("{label} changed"),
                Edit::From(other) => {
                    let o = self.decl(other).map_or(other.as_str(), |d| d.label.as_str());
                    format!("{label} = {o}")
                }
                Edit::Now => format!("{label} now"),
                Edit::ModeBits { add, remove } => format!("{label} {}", mode::describe_change(*add, *remove)),
                Edit::ModeExact { files, dirs, x_only } if files == dirs && !x_only => {
                    format!("{label} {} ({files:o})", mode::text(*files))
                }
                Edit::ModeExact { files, dirs, x_only } => format!(
                    "{label} {:o} for files, {:o} for folders{}",
                    files,
                    dirs,
                    if *x_only { ", execute only where it was" } else { "" }
                ),
                Edit::Map { put, remove } => {
                    let mut s = Vec::new();
                    if !put.is_empty() {
                        s.push(format!("{} set", put.keys().cloned().collect::<Vec<_>>().join(", ")));
                    }
                    if !remove.is_empty() {
                        s.push(format!("{} removed", remove.join(", ")));
                    }
                    format!("{label}: {}", s.join("; "))
                }
            });
        }
        parts.join(", ")
    }

    /// Requests that put back what the edits change, from the values the
    /// items had: (names, changes), one per group of items with the same
    /// old values. Only for the items themselves (never what is inside).
    pub fn undo(&self, changes: &[(String, PropChange)]) -> UndoGroups {
        let mut groups: UndoGroups = Vec::new();
        for item in &self.items {
            let mut back = Vec::new();
            for (key, change) in changes {
                if !self.decl(key).is_none_or(|d| d.applies_to(item.kind)) {
                    continue;
                }
                let Some(old) = item.values.get(key) else { continue };
                if old == &PropValue::Null {
                    continue;
                }
                let c = match (change, old) {
                    (PropChange::Mode(_), v) => {
                        let Some(m) = v.as_i64() else { continue };
                        PropChange::Mode(ModeChange::same(ModeOp::Set(m as u32 & xcmd_protocol::props::MODE_BITS)))
                    }
                    (PropChange::Map { put, remove }, PropValue::Map(m)) => {
                        let mut back_put = BTreeMap::new();
                        let mut back_remove = Vec::new();
                        for k in put.keys().chain(remove.iter()) {
                            match m.get(k) {
                                Some(v) => {
                                    back_put.insert(k.clone(), v.clone());
                                }
                                None if put.contains_key(k) => back_remove.push(k.clone()),
                                None => {}
                            }
                        }
                        PropChange::Map { put: back_put, remove: back_remove }
                    }
                    (PropChange::Map { .. }, _) => continue,
                    (_, PropValue::Principal { id, .. }) => PropChange::Set(PropValue::Principal { id: id.clone(), name: None }),
                    (_, v) => PropChange::Set(v.clone()),
                };
                back.push((key.clone(), c));
            }
            if back.is_empty() {
                continue;
            }
            match groups.iter_mut().find(|(_, b)| *b == back) {
                Some(g) => g.0.push(item.name.clone()),
                None => groups.push((vec![item.name.clone()], back)),
            }
        }
        groups
    }
}

/// The same value, telling a principal by its id only (the name may be
/// missing on one).
fn same(a: &PropValue, b: &PropValue) -> bool {
    match (a, b) {
        (PropValue::Principal { id: x, .. }, PropValue::Principal { id: y, .. }) => x == y,
        (PropValue::Int(x), PropValue::Float(y)) | (PropValue::Float(y), PropValue::Int(x)) => (*x as f64) == *y,
        _ => a == b,
    }
}

/// A date and time typed by the user, in local time: `2026-12-10 22:29`,
/// with seconds, or a date alone (midnight). Seconds since the epoch. Of a
/// time the clocks show twice (set back in autumn), the first; None for one
/// they skip.
pub fn parse_local_time(s: &str) -> Option<i64> {
    parse_time_in(s, &jiff::tz::TimeZone::system())
}

fn parse_time_in(s: &str, zone: &jiff::tz::TimeZone) -> Option<i64> {
    use jiff::civil::{Date, DateTime, Time};
    let s = s.trim();
    let typed = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| DateTime::strptime(f, s).ok())
        .or_else(|| Date::strptime("%Y-%m-%d", s).ok().map(|d| d.to_datetime(Time::midnight())))?;
    let at = zone.to_timestamp(typed).ok()?;
    (zone.to_datetime(at) == typed).then(|| at.as_second())
}

/// Seconds since the epoch as the user types them back: local time with
/// seconds (`2026-12-10 22:29:05`).
pub fn format_local_time(secs: f64) -> String {
    let whole = secs.floor() as i64;
    crate::fmt::local(whole).map_or_else(String::new, |t| t.strftime("%Y-%m-%d %H:%M:%S").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::group;

    fn sel() -> Selection {
        let decls = vec![
            PropDecl::new("readonly", "Read-only", PropType::Flag, group::ATTRIBUTES).recurse().only(Kind::File),
            PropDecl::new("hidden", "Hidden", PropType::Flag, group::ATTRIBUTES).recurse(),
            PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS).recurse(),
            PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit(),
            PropDecl::new("created", "Created", PropType::DateTime, group::TIMES).edit(),
            PropDecl::new("tags", "Tags", PropType::Map, "s3").edit(),
        ];
        let mut s = Selection::new(decls, [("a".into(), Kind::File), ("b".into(), Kind::File), ("d".into(), Kind::Dir)]);
        let v = |pairs: &[(&str, PropValue)]| pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        s.got(PropItem { name: "a".into(), values: v(&[("readonly", PropValue::Bool(true)), ("hidden", PropValue::Bool(false)), ("mode", PropValue::Int(0o644))]) });
        s.got(PropItem { name: "b".into(), values: v(&[("readonly", PropValue::Bool(true)), ("hidden", PropValue::Bool(true)), ("mode", PropValue::Int(0o600))]) });
        s.got(PropItem { name: "d".into(), values: v(&[("hidden", PropValue::Bool(false)), ("mode", PropValue::Int(0o755))]) });
        s
    }

    #[test]
    fn merges_values() {
        let s = sel();
        // The folder has no Read-only: it doesn't make it mixed.
        assert_eq!(s.merged("readonly"), Merged::Same(&PropValue::Bool(true)));
        assert_eq!(s.merged("hidden"), Merged::Mixed);
        assert_eq!(s.merged("modified"), Merged::Absent);
        assert_eq!(s.mode_bit(0o400), Some(true));
        assert_eq!(s.mode_bit(0o040), None);
        assert_eq!(s.mode_bit(0o002), Some(false));
        assert_eq!(s.counts(), (2, 1));
    }

    #[test]
    fn dates_set_to_now_get_the_same_second() {
        let mut s = sel();
        s.set_edit("modified", Some(Edit::Now));
        s.set_edit("created", Some(Edit::Now));
        let c = s.changes();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].1, c[1].1);
        assert!(matches!(&c[0].1, PropChange::Set(PropValue::Int(t)) if *t > 1_700_000_000));
        assert_eq!(s.summary(), "Modified now, Created now");
    }

    #[test]
    fn edits_become_relative_changes() {
        let mut s = sel();
        s.set_edit("readonly", Some(Edit::Value(PropValue::Bool(true)))); // all have it already
        s.set_edit("hidden", Some(Edit::Value(PropValue::Bool(false))));
        s.set_edit("mode", Some(Edit::ModeBits { add: 0o100, remove: 0o002 }));
        let c = s.changes();
        assert_eq!(
            c,
            vec![
                ("hidden".into(), PropChange::Set(PropValue::Bool(false))),
                ("mode".into(), PropChange::Mode(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o002 }))),
            ]
        );
        assert_eq!(s.summary(), "Hidden off, Permissions u+x,o-w");
        assert!(s.any_recursive());
        // A change that changes nothing is no change.
        s.set_edit("mode", Some(Edit::ModeBits { add: 0o400, remove: 0 }));
        s.set_edit("hidden", None);
        assert!(s.changes().is_empty());
    }

    #[test]
    fn undo_restores_each_items_values() {
        let s = sel();
        let changes = vec![
            ("hidden".to_owned(), PropChange::Set(PropValue::Bool(true))),
            ("mode".to_owned(), PropChange::Mode(ModeChange::same(ModeOp::Set(0o700)))),
        ];
        let undo = s.undo(&changes);
        assert_eq!(undo.len(), 3, "a, b and d had different values");
        assert_eq!(undo[0].0, vec!["a"]);
        assert_eq!(
            undo[0].1,
            vec![
                ("hidden".into(), PropChange::Set(PropValue::Bool(false))),
                ("mode".into(), PropChange::Mode(ModeChange::same(ModeOp::Set(0o644)))),
            ]
        );
        // Items with the same old values share a request.
        let only_ro = vec![("readonly".to_owned(), PropChange::Set(PropValue::Bool(false)))];
        let undo = s.undo(&only_ro);
        assert_eq!(undo, vec![(vec!["a".to_owned(), "b".to_owned()], vec![("readonly".to_owned(), PropChange::Set(PropValue::Bool(true)))])]);
    }

    #[test]
    fn undo_of_maps_puts_back_and_removes() {
        let mut s = sel();
        let old: BTreeMap<String, String> = [("env".to_owned(), "dev".to_owned())].into();
        s.got(PropItem { name: "a".into(), values: vec![("tags".into(), PropValue::Map(old))] });
        let changes = vec![(
            "tags".to_owned(),
            PropChange::Map { put: [("env".to_owned(), "prod".to_owned()), ("team".to_owned(), "web".to_owned())].into(), remove: vec![] },
        )];
        let undo = s.undo(&changes);
        assert_eq!(
            undo[0].1,
            vec![("tags".into(), PropChange::Map { put: [("env".to_owned(), "dev".to_owned())].into(), remove: vec!["team".into()] })]
        );
    }

    #[test]
    fn local_times() {
        let t = parse_local_time("2026-12-10 22:29:05").unwrap();
        assert_eq!(format_local_time(t as f64), "2026-12-10 22:29:05");
        assert_eq!(parse_local_time("2026-12-10 22:29").unwrap() + 5, t);
        assert!(parse_local_time("2026-12-10").is_some());
        assert!(parse_local_time("yesterday").is_none());
        assert_eq!(parse_local_time("2026-1-5 9:05"), parse_local_time("2026-01-05 09:05:00"));
        assert_eq!(format_local_time(1e18), "", "out of range");
    }

    #[test]
    fn times_the_clocks_show_twice_or_skip() {
        let zone = jiff::tz::TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(parse_time_in("2026-07-01 12:00", &zone), Some(1_782_900_000));
        assert_eq!(parse_time_in("2026-10-25 02:30", &zone), Some(1_792_888_200), "the first, still summer time");
        assert_eq!(parse_time_in("2026-03-29 02:30", &zone), None, "from 2 straight to 3");
        assert_eq!(parse_time_in("2026-03-29 03:00", &zone), Some(1_774_746_000));
    }
}
