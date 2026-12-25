//! `props`, `set_props` and `principals`: what the file system knows about
//! an item beyond its columns, and changing it.
//!
//! The properties differ by system (see [`decls`]): Windows has attributes,
//! three times, an owner and an ACL (shown, not edited: the system's
//! Security dialog does that); Unix has a mode, an owner and a group, and
//! times; macOS adds the Hidden and Locked flags.
//!
//! `set_props` is a long operation in the drive queue, like `delete`. With
//! `recurse` it walks depth first, **never following links**, and changes a
//! folder only after its contents, so that taking away write or execute
//! permission from a folder can't lock the walk out halfway.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;
#[cfg(windows)]
pub(crate) use windows::wide;

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xcmd_protocol::{code, group, Kind, PropChange, PropDecl, PropItem, PropType, PropValue, Response};

use crate::job::{Answer, Cancelled, Job, Outcome};
use crate::send;

/// The properties this system has: its own, and the file version of
/// executables, which every system can read.
pub fn decls() -> Vec<PropDecl> {
    let mut d = sys::decls();
    let at = d.iter().position(|d| d.key == "target").map_or(0, |i| i + 1);
    d.insert(at, PropDecl::new("version", "File version", PropType::Text, group::GENERAL).only(Kind::File));
    d
}

/// What the plugin announces in `ops` for properties.
pub fn ops() -> &'static [&'static str] {
    sys::OPS
}

/// The values of one item. Cheap ones only when `slow` is false (Windows'
/// owner and ACL take a lookup each, so they come in a second pass).
fn read(path: &Path, slow: bool) -> io::Result<Vec<(String, PropValue)>> {
    let own = fs::symlink_metadata(path)?;
    let mut v = sys::read(path, &own, slow)?;
    // Reading it opens the file, so it comes with the slow values.
    if slow && own.is_file() && has_version_ext(path) {
        if let Some(version) = crate::file_version(path) {
            v.push(("version".into(), PropValue::Text(version)));
        }
    }
    Ok(v)
}

/// Whether the file is of a kind that has a version (as the Version column).
fn has_version_ext(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    crate::VERSION_EXTS.contains(&ext.as_str())
}

/// Answers `props`: every item's cheap values first, then, on systems that
/// have them, the slow ones again per item.
pub fn props(id: u64, dir: &str, names: &[String], cancel: &AtomicBool) {
    let passes: &[bool] = if sys::HAS_SLOW { &[false, true] } else { &[true] };
    for &slow in passes {
        let mut items = Vec::new();
        let mut last = Instant::now();
        for name in names {
            if cancel.load(Ordering::Relaxed) {
                send(&Response::error(id, code::CANCELLED, "Cancelled"));
                return;
            }
            // An item that is gone (or can't be read) has no properties.
            if let Ok(values) = read(&Path::new(dir).join(name), slow) {
                items.push(PropItem { name: name.clone(), values });
            }
            if items.len() >= 64 || last.elapsed() >= Duration::from_millis(40) {
                send(&Response::Props { id, items: std::mem::take(&mut items) });
                last = Instant::now();
            }
        }
        if !items.is_empty() {
            send(&Response::Props { id, items });
        }
    }
    send(&Response::Done { id, path: None, parent: None, name: None });
}

/// Answers `principals`.
pub fn principals(id: u64, kind: &str, prefix: &str) {
    match sys::principals(kind, prefix) {
        Some(items) => {
            send(&Response::Principals { id, items });
            send(&Response::Done { id, path: None, parent: None, name: None });
        }
        None => send(&Response::error(id, code::UNSUPPORTED, "unsupported operation \"principals\"")),
    }
}

/// A checked `set_props`: each change with its declaration, principals
/// resolved to ids.
pub(crate) struct Changes {
    pub items: Vec<(PropDecl, PropChange)>,
}

impl Changes {
    /// Only what applies inside the named folders.
    fn recursive(&self) -> Changes {
        Changes { items: self.items.iter().filter(|(d, _)| d.recurse).cloned().collect() }
    }

    pub fn get(&self, key: &str) -> Option<&PropChange> {
        self.items.iter().find(|(d, _)| d.key == key).map(|(_, c)| c)
    }
}

/// Checks the request's changes against the declarations: every key known
/// and editable, every value of the right type. Err: the message for an
/// `invalid_value` error.
fn check(set: &[(String, PropChange)]) -> Result<Changes, String> {
    let decls = decls();
    let mut items = Vec::new();
    for (key, change) in set {
        let decl = decls.iter().find(|d| &d.key == key).ok_or_else(|| format!("Unknown property “{key}”"))?;
        if !decl.editable() {
            return Err(format!("“{}” can't be changed", decl.label));
        }
        let ok = match (&decl.kind, change) {
            (PropType::Flag, PropChange::Set(PropValue::Bool(_))) => true,
            (PropType::DateTime, PropChange::Set(v)) => v.as_f64().is_some_and(f64::is_finite),
            (PropType::DateTime, PropChange::From(other)) => {
                decls.iter().any(|d| &d.key == other && d.kind == PropType::DateTime)
            }
            (PropType::Mode, PropChange::Mode(_)) => true,
            (PropType::Principal, PropChange::Set(PropValue::Principal { .. })) => true,
            (PropType::Principal, PropChange::Set(PropValue::Text(_) | PropValue::Int(_))) => true,
            _ => false,
        };
        if !ok {
            return Err(format!("Invalid value for “{}”", decl.label));
        }
        let change = match (&decl.kind, change) {
            (PropType::Principal, PropChange::Set(v)) => {
                let id = sys::resolve_principal(&decl.key, v)?;
                PropChange::Set(PropValue::Principal { id, name: None })
            }
            _ => change.clone(),
        };
        items.push((decl.clone(), change));
    }
    Ok(Changes { items })
}

/// Runs a `set_props` request to the end.
pub fn set_props(
    id: u64,
    dir: &str,
    names: &[String],
    set: &[(String, PropChange)],
    recurse: bool,
    cancel: &AtomicBool,
    answers: Receiver<Answer>,
) {
    let changes = match check(set) {
        Ok(c) => c,
        Err(m) => return send(&Response::error(id, code::INVALID_VALUE, m)),
    };
    let mut job = Job::new(id, dir, cancel, answers);
    let base = job.dir.clone();
    match crate::queue::enter(&mut job, &[&base]) {
        Ok(slot) => {
            let result = job.set_all(names, &changes, recurse);
            job.finish(result);
            drop(slot);
        }
        Err(cancelled) => job.finish(Err(cancelled)),
    }
}

impl Job<'_> {
    fn set_all(&mut self, names: &[String], changes: &Changes, recurse: bool) -> Result<(), Cancelled> {
        let inside = changes.recursive();
        let recurse = recurse && !inside.items.is_empty();
        if !recurse {
            self.total = Some(names.len() as u64);
        }
        self.progress(true);
        for name in names {
            let path = self.dir.join(name);
            let outcome = self.set_tree(&path, name, changes, recurse.then_some(&inside))?;
            if outcome == Outcome::Done {
                if let Ok(values) = read(&path, true) {
                    send(&Response::Props { id: self.id, items: vec![PropItem { name: name.clone(), values }] });
                }
                send(&Response::Item { id: self.id, name: name.clone(), to: None });
            }
        }
        Ok(())
    }

    /// Changes `path` (and, with `inside`, everything in it first).
    fn set_tree(&mut self, path: &Path, rel: &str, changes: &Changes, inside: Option<&Changes>) -> Result<Outcome, Cancelled> {
        self.check_cancel()?;
        let own = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) => return self.retry_or_skip(path, rel, changes, Some(e)),
        };
        if let Some(inside) = inside.filter(|_| own.is_dir()) {
            // Contents that can't be listed are a question too.
            let children = loop {
                match fs::read_dir(path) {
                    Ok(rd) => break Some(rd.filter_map(Result::ok).map(|de| de.file_name()).collect::<Vec<_>>()),
                    Err(e) => {
                        if !self.ask_error(rel, "read", &e)? {
                            self.skip()?;
                            break None;
                        }
                    }
                }
            };
            let mut children = children.unwrap_or_default();
            children.sort();
            for child in children {
                let child_rel = format!("{rel}{}{}", std::path::MAIN_SEPARATOR, child.to_string_lossy());
                self.set_tree(&path.join(&child), &child_rel, inside, Some(inside))?;
            }
        }
        self.retry_or_skip(path, rel, changes, None)
    }

    /// Applies `changes` to one item, asking what to do on an error.
    fn retry_or_skip(&mut self, path: &Path, rel: &str, changes: &Changes, mut err: Option<io::Error>) -> Result<Outcome, Cancelled> {
        loop {
            self.current = Some(rel.to_owned());
            let result = match err.take() {
                Some(e) => Err(e),
                None => apply(path, changes),
            };
            match result {
                Ok(()) => {
                    self.done += 1;
                    self.progress(false);
                    return Ok(Outcome::Done);
                }
                Err(e) => {
                    if !self.ask_error(rel, "change", &e)? {
                        return self.skip();
                    }
                }
            }
        }
    }
}

/// Applies the changes that concern this item (a folder has no Read-only
/// on Windows, a link has no mode on Unix…).
fn apply(path: &Path, changes: &Changes) -> io::Result<()> {
    let own = fs::symlink_metadata(path)?;
    let kind = if own.is_dir() { Kind::Dir } else { Kind::File };
    let applicable = Changes {
        items: changes.items.iter().filter(|(d, _)| d.applies_to(kind)).cloned().collect(),
    };
    if applicable.items.is_empty() {
        return Ok(());
    }
    sys::apply(path, &own, &applicable)
}

/// Seconds since the epoch (with a fraction) as a time.
pub(crate) fn to_time(secs: f64) -> io::Result<SystemTime> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid date");
    if !secs.is_finite() {
        return Err(invalid());
    }
    let d = Duration::try_from_secs_f64(secs.abs()).map_err(|_| invalid())?;
    if secs >= 0.0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }.ok_or_else(invalid)
}

/// A time as seconds since the epoch, with a fraction if it has one.
pub(crate) fn from_time(t: SystemTime) -> PropValue {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    };
    if secs.fract() == 0.0 { PropValue::Int(secs as i64) } else { PropValue::Float(secs) }
}

/// The time an item gets from a `datetime` change: the value, or the item's
/// own value of another time (`from`), read by `own_time`.
pub(crate) fn time_for(change: &PropChange, own_time: impl Fn(&str) -> Option<SystemTime>) -> io::Result<Option<SystemTime>> {
    match change {
        PropChange::Set(v) => Ok(Some(to_time(v.as_f64().unwrap_or(f64::NAN))?)),
        PropChange::From(other) => match own_time(other) {
            Some(t) => Ok(Some(t)),
            None => Err(io::Error::other(format!("it has no {other} time"))),
        },
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_round_trip() {
        for secs in [0.0, 1_700_000_000.0, 1_700_000_000.25, -86_400.5] {
            let t = to_time(secs).unwrap();
            assert_eq!(from_time(t).as_f64().unwrap(), secs);
        }
        assert!(to_time(f64::NAN).is_err());
        assert_eq!(from_time(to_time(5.0).unwrap()), PropValue::Int(5));
    }

    #[test]
    fn checks_changes_against_declarations() {
        assert!(check(&[("nope".into(), PropChange::Set(PropValue::Bool(true)))]).is_err());
        assert!(check(&[("modified".into(), PropChange::Set(PropValue::Text("x".into())))]).is_err());
        assert!(check(&[("modified".into(), PropChange::From("nope".into()))]).is_err());
        let ok = check(&[("modified".into(), PropChange::Set(PropValue::Int(1)))]).unwrap();
        assert_eq!(ok.items.len(), 1);
    }

    #[test]
    fn executables_have_a_file_version() {
        assert!(decls().iter().any(|d| d.key == "version" && d.group == group::GENERAL && !d.editable()));
        let dir = std::env::temp_dir().join(format!("xcmd-props-version-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("lib.DLL"), crate::pe::test_image()).unwrap();
        fs::write(dir.join("lib.txt"), crate::pe::test_image()).unwrap();
        let version = |name: &str, slow: bool| {
            let v = read(&dir.join(name), slow).unwrap();
            v.into_iter().find(|(k, _)| k == "version").map(|(_, v)| v)
        };
        let got = (version("lib.DLL", true), version("lib.DLL", false), version("lib.txt", true));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got, (Some(PropValue::Text("1.2.3.4".into())), None, None));
    }
}
