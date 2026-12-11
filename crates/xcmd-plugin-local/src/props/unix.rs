//! Properties on Linux, macOS and other Unix systems: mode, owner and
//! group, times, and on macOS the Hidden and Locked flags.

use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use xcmd_protocol::{group, op, PropChange, PropDecl, PropType, PropValue, Principal};

use super::{from_time, time_for, Changes};

pub const OPS: &[&str] = &[op::PROPS, op::SET_PROPS, op::PRINCIPALS];
pub const HAS_SLOW: bool = false;

pub fn decls() -> Vec<PropDecl> {
    let mut d = vec![
        PropDecl::new("target", "Link target", PropType::Text, group::GENERAL),
        PropDecl::new("inode", "Inode", PropType::Number, group::GENERAL),
        PropDecl::new("device", "Device", PropType::Number, group::GENERAL),
        PropDecl::new("links", "Hard links", PropType::Number, group::GENERAL),
        PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS).recurse(),
        PropDecl::new("owner", "Owner", PropType::Principal, group::PERMISSIONS)
            .recurse()
            .hint("only the superuser can change it"),
        PropDecl::new("group", "Group", PropType::Principal, group::PERMISSIONS)
            .recurse()
            .hint("any group you are a member of"),
        PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("accessed", "Accessed", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("changed", "Status changed", PropType::DateTime, group::TIMES),
        PropDecl::new("created", "Created", PropType::DateTime, group::TIMES),
    ];
    if cfg!(target_os = "macos") {
        d.push(PropDecl::new("hidden", "Hidden", PropType::Flag, group::ATTRIBUTES).recurse());
        d.push(
            PropDecl::new("locked", "Locked", PropType::Flag, group::ATTRIBUTES)
                .recurse()
                .hint("can't be changed, renamed or deleted"),
        );
    }
    d
}

#[cfg(target_os = "macos")]
const UF_IMMUTABLE: u32 = 0x0000_0002;
#[cfg(target_os = "macos")]
const UF_HIDDEN: u32 = 0x0000_8000;

fn time(secs: i64, nsec: i64) -> SystemTime {
    let base = if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
    };
    base + Duration::from_nanos(nsec.clamp(0, 999_999_999) as u64)
}

fn own_time(own: &fs::Metadata, key: &str) -> Option<SystemTime> {
    match key {
        "modified" => Some(time(own.mtime(), own.mtime_nsec())),
        "accessed" => Some(time(own.atime(), own.atime_nsec())),
        "changed" => Some(time(own.ctime(), own.ctime_nsec())),
        "created" => own.created().ok(),
        _ => None,
    }
}

pub fn read(path: &Path, own: &fs::Metadata, _slow: bool) -> io::Result<Vec<(String, PropValue)>> {
    let link = own.file_type().is_symlink();
    let mut v: Vec<(String, PropValue)> = Vec::with_capacity(14);
    if link {
        let target = fs::read_link(path).map(|t| t.to_string_lossy().into_owned());
        v.push(("target".into(), target.map_or(PropValue::Null, PropValue::Text)));
    } else {
        // A link's own mode means nothing (and can't be changed).
        v.push(("mode".into(), PropValue::Int(i64::from(own.mode() & 0o7777))));
    }
    v.push(("inode".into(), PropValue::Int(own.ino() as i64)));
    v.push(("device".into(), PropValue::Int(own.dev() as i64)));
    v.push(("links".into(), PropValue::Int(own.nlink() as i64)));
    v.push(("owner".into(), PropValue::Principal { id: own.uid().to_string(), name: user_name(own.uid()) }));
    v.push(("group".into(), PropValue::Principal { id: own.gid().to_string(), name: group_name(own.gid()) }));
    for key in ["modified", "accessed", "changed", "created"] {
        if let Some(t) = own_time(own, key) {
            v.push((key.into(), from_time(t)));
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        let flags = own.st_flags();
        v.push(("hidden".into(), PropValue::Bool(flags & UF_HIDDEN != 0)));
        v.push(("locked".into(), PropValue::Bool(flags & UF_IMMUTABLE != 0)));
    }
    Ok(v)
}

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn apply(path: &Path, own: &fs::Metadata, changes: &Changes) -> io::Result<()> {
    let link = own.file_type().is_symlink();
    #[cfg(target_os = "macos")]
    let mut flags = {
        use std::os::macos::fs::MetadataExt as _;
        own.st_flags()
    };
    // A locked item can't be changed: unlock first, lock again last.
    #[cfg(target_os = "macos")]
    {
        if flags & UF_IMMUTABLE != 0 {
            set_flags(path, flags & !UF_IMMUTABLE)?;
            flags &= !UF_IMMUTABLE;
        }
    }

    // Owner and group first: changing them clears the set-ID bits.
    let id = |key: &str| match changes.get(key) {
        Some(PropChange::Set(PropValue::Principal { id, .. })) => id.parse::<u32>().ok(),
        _ => None,
    };
    let (uid, gid) = (id("owner"), id("group"));
    if (uid.is_some_and(|u| u != own.uid())) || (gid.is_some_and(|g| g != own.gid())) {
        std::os::unix::fs::lchown(path, uid, gid)?;
    }

    if let (Some(PropChange::Mode(m)), false) = (changes.get("mode"), link) {
        let now = fs::symlink_metadata(path)?.mode();
        let new = m.apply(now, own.is_dir()) & 0o7777;
        if new != now & 0o7777 {
            fs::set_permissions(path, fs::Permissions::from_mode(new))?;
        }
    }

    let modified = changes.get("modified").map(|c| time_for(c, |k| own_time(own, k))).transpose()?.flatten();
    let accessed = changes.get("accessed").map(|c| time_for(c, |k| own_time(own, k))).transpose()?.flatten();
    if modified.is_some() || accessed.is_some() {
        set_times(path, accessed, modified)?;
    }

    #[cfg(target_os = "macos")]
    {
        let mut new = flags;
        if let Some(PropChange::Set(PropValue::Bool(b))) = changes.get("hidden") {
            new = if *b { new | UF_HIDDEN } else { new & !UF_HIDDEN };
        }
        let locked = match changes.get("locked") {
            Some(PropChange::Set(PropValue::Bool(b))) => *b,
            _ => {
                use std::os::macos::fs::MetadataExt as _;
                own.st_flags() & UF_IMMUTABLE != 0
            }
        };
        if locked {
            new |= UF_IMMUTABLE;
        }
        if new != flags {
            set_flags(path, new)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn set_flags(path: &Path, flags: u32) -> io::Result<()> {
    let c = cpath(path)?;
    // SAFETY: `c` is a valid NUL-terminated path.
    check(unsafe { libc::lchflags(c.as_ptr(), flags as _) })
}

fn timespec(t: Option<SystemTime>) -> libc::timespec {
    // SAFETY: an all-zero timespec is valid; fields are set below.
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    match t {
        None => ts.tv_nsec = libc::UTIME_OMIT,
        Some(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => {
                ts.tv_sec = d.as_secs() as libc::time_t;
                ts.tv_nsec = d.subsec_nanos() as _;
            }
            Err(e) => {
                // Before 1970: seconds round down, nanoseconds stay positive.
                let d = e.duration();
                let (mut s, mut n) = (-(d.as_secs() as i64), -(d.subsec_nanos() as i64));
                if n < 0 {
                    s -= 1;
                    n += 1_000_000_000;
                }
                ts.tv_sec = s as libc::time_t;
                ts.tv_nsec = n as _;
            }
        },
    }
    ts
}

/// Sets the access and modification times of the item itself (a link's
/// own, never its target's), leaving out what is None.
fn set_times(path: &Path, accessed: Option<SystemTime>, modified: Option<SystemTime>) -> io::Result<()> {
    let c = cpath(path)?;
    let times = [timespec(accessed), timespec(modified)];
    // SAFETY: `c` is a valid path and `times` holds two timespecs.
    check(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })
}

// --------------------------------------------------------------- names --

/// getpwent/getgrent walk a shared cursor; one walk at a time.
static ENT: Mutex<()> = Mutex::new(());

fn buf_len(name: libc::c_int) -> usize {
    // SAFETY: sysconf has no preconditions.
    let n = unsafe { libc::sysconf(name) };
    if n > 0 { n as usize } else { 16 * 1024 }
}

fn lossy(p: *const libc::c_char) -> String {
    // SAFETY: called with strings from passwd/group records, NUL-terminated.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

pub fn user_name(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; buf_len(libc::_SC_GETPW_R_SIZE_MAX)];
    // SAFETY: zeroed passwd is valid storage; the buffer outlives the call
    // and `result` points into `pw` only on success.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let rc = libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut result);
        (rc == 0 && !result.is_null() && !pw.pw_name.is_null()).then(|| lossy(pw.pw_name))
    }
}

pub fn group_name(gid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; buf_len(libc::_SC_GETGR_R_SIZE_MAX)];
    // SAFETY: as in `user_name`.
    unsafe {
        let mut gr: libc::group = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let rc = libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut result);
        (rc == 0 && !result.is_null() && !gr.gr_name.is_null()).then(|| lossy(gr.gr_name))
    }
}

fn user_id(name: &str) -> Option<u32> {
    let c = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; buf_len(libc::_SC_GETPW_R_SIZE_MAX)];
    // SAFETY: as in `user_name`.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let rc = libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut result);
        (rc == 0 && !result.is_null()).then_some(pw.pw_uid)
    }
}

fn group_id(name: &str) -> Option<u32> {
    let c = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; buf_len(libc::_SC_GETGR_R_SIZE_MAX)];
    // SAFETY: as in `user_name`.
    unsafe {
        let mut gr: libc::group = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let rc = libc::getgrnam_r(c.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut result);
        (rc == 0 && !result.is_null()).then_some(gr.gr_gid)
    }
}

/// The numeric id for an owner or group given by id or by name.
pub fn resolve_principal(key: &str, v: &PropValue) -> Result<String, String> {
    let text = match v {
        PropValue::Principal { id, .. } => id.clone(),
        PropValue::Text(t) => t.trim().to_owned(),
        PropValue::Int(i) => i.to_string(),
        _ => String::new(),
    };
    if let Ok(n) = text.parse::<u32>() {
        return Ok(n.to_string());
    }
    let found = if key == "group" { group_id(&text) } else { user_id(&text) };
    match found {
        Some(id) => Ok(id.to_string()),
        None if key == "group" => Err(format!("There is no group “{text}”")),
        None => Err(format!("There is no user “{text}”")),
    }
}

const MAX_PRINCIPALS: usize = 200;

/// Users or groups whose name starts with `prefix` (ignoring case), by name.
pub fn principals(kind: &str, prefix: &str) -> Option<Vec<Principal>> {
    let prefix = prefix.to_lowercase();
    let mut out = Vec::new();
    let _guard = ENT.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the *ent functions are only used under ENT; the returned
    // records are copied out before the next call.
    unsafe {
        if kind == "group" {
            libc::setgrent();
            loop {
                let g = libc::getgrent();
                if g.is_null() {
                    break;
                }
                let name = lossy((*g).gr_name);
                if name.to_lowercase().starts_with(&prefix) {
                    out.push(Principal { id: (*g).gr_gid.to_string(), name: Some(name) });
                }
            }
            libc::endgrent();
        } else {
            libc::setpwent();
            loop {
                let p = libc::getpwent();
                if p.is_null() {
                    break;
                }
                let name = lossy((*p).pw_name);
                if name.to_lowercase().starts_with(&prefix) {
                    out.push(Principal { id: (*p).pw_uid.to_string(), name: Some(name) });
                }
            }
            libc::endpwent();
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.id == b.id);
    out.truncate(MAX_PRINCIPALS);
    Some(out)
}
