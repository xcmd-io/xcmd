//! Properties on Windows: attributes, the three times, owner, file ID and
//! hard links, and a read-only summary of the ACL. Permissions themselves
//! are changed in the system's Security dialog, which xcmd opens.

use std::ffi::c_void;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileTimesExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::SystemTime;

use xcmd_protocol::{group, op, Kind, PropChange, PropDecl, PropType, PropValue, Principal};

use super::{from_time, time_for, Changes};

pub const OPS: &[&str] = &[op::PROPS, op::SET_PROPS];
/// The owner and the ACL take a lookup each, so they come in a second pass.
pub const HAS_SLOW: bool = true;

const READONLY: u32 = 0x1;
const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;
const ARCHIVE: u32 = 0x20;
const NORMAL: u32 = 0x80;
const TEMPORARY: u32 = 0x100;
const SPARSE: u32 = 0x200;
const REPARSE_POINT: u32 = 0x400;
const COMPRESSED: u32 = 0x800;
const OFFLINE: u32 = 0x1000;
const NOT_CONTENT_INDEXED: u32 = 0x2000;
const ENCRYPTED: u32 = 0x4000;
/// What SetFileAttributesW can change.
const SETTABLE: u32 = READONLY | HIDDEN | SYSTEM | ARCHIVE | TEMPORARY | OFFLINE | NOT_CONTENT_INDEXED;

/// The flags that can be changed, by property key.
const EDITABLE: &[(&str, u32)] =
    &[("readonly", READONLY), ("hidden", HIDDEN), ("system", SYSTEM), ("archive", ARCHIVE), ("not_indexed", NOT_CONTENT_INDEXED)];
/// The flags that are only shown.
const SHOWN: &[(&str, u32)] =
    &[("compressed", COMPRESSED), ("encrypted", ENCRYPTED), ("sparse", SPARSE), ("offline", OFFLINE), ("reparse", REPARSE_POINT)];

pub fn decls() -> Vec<PropDecl> {
    let flag = |key: &str, label: &str| PropDecl::new(key, label, PropType::Flag, group::ATTRIBUTES);
    vec![
        PropDecl::new("target", "Link target", PropType::Text, group::GENERAL),
        PropDecl::new("owner", "Owner", PropType::Text, group::GENERAL),
        PropDecl::new("file_id", "File ID", PropType::Text, group::GENERAL),
        PropDecl::new("links", "Hard links", PropType::Number, group::GENERAL),
        // Windows ignores Read-only on folders, so it isn't offered there.
        flag("readonly", "Read-only").recurse().only(Kind::File),
        flag("hidden", "Hidden").recurse(),
        flag("system", "System").recurse().hint("may need administrator rights"),
        flag("archive", "Archive").recurse(),
        flag("not_indexed", "Not content indexed").recurse(),
        flag("compressed", "Compressed"),
        flag("encrypted", "Encrypted"),
        flag("sparse", "Sparse"),
        flag("offline", "Offline"),
        flag("reparse", "Reparse point"),
        PropDecl::new("created", "Created", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("accessed", "Accessed", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("acl", "Access", PropType::Text, group::PERMISSIONS)
            .hint("Change them on the Security tab of Windows' own Properties window."),
    ]
}

fn own_time(own: &fs::Metadata, key: &str) -> Option<SystemTime> {
    match key {
        "created" => own.created().ok(),
        "modified" => own.modified().ok(),
        "accessed" => own.accessed().ok(),
        _ => None,
    }
}

/// The path as a NUL-terminated wide string; long absolute paths get the
/// `\\?\` prefix, since the plain API stops at 260 characters.
pub fn wide(path: &Path) -> Vec<u16> {
    let s = path.as_os_str();
    let text = s.to_string_lossy();
    let mut out: Vec<u16> = if text.len() >= 248 && !text.starts_with(r"\\?\") {
        let prefixed = match text.strip_prefix(r"\\") {
            Some(unc) => format!(r"\\?\UNC\{unc}"),
            None => format!(r"\\?\{text}"),
        };
        std::ffi::OsStr::new(&prefixed).encode_wide().collect()
    } else {
        s.encode_wide().collect()
    };
    out.push(0);
    out
}

const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens the item itself (a folder, or a link rather than its target) with
/// `access`.
fn open(path: &Path, access: u32) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct ByHandleFileInformation {
    attributes: u32,
    creation: FileTime,
    last_access: FileTime,
    last_write: FileTime,
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
extern "system" {
    fn GetNamedSecurityInfoW(
        name: *const u16,
        object_type: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn LookupAccountSidW(
        system: *const u16,
        sid: *mut c_void,
        name: *mut u16,
        name_len: *mut u32,
        domain: *mut u16,
        domain_len: *mut u32,
        sid_use: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> i32;
    fn GetAce(acl: *mut c_void, index: u32, ace: *mut *mut c_void) -> i32;
}

const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 0x1;
const DACL_SECURITY_INFORMATION: u32 = 0x4;

pub fn read(path: &Path, own: &fs::Metadata, slow: bool) -> io::Result<Vec<(String, PropValue)>> {
    let attrs = own.file_attributes();
    let mut v: Vec<(String, PropValue)> = Vec::with_capacity(20);
    if own.file_type().is_symlink() || attrs & REPARSE_POINT != 0 {
        if let Ok(t) = fs::read_link(path) {
            v.push(("target".into(), PropValue::Text(t.to_string_lossy().into_owned())));
        }
    }
    for (key, bit) in EDITABLE.iter().chain(SHOWN) {
        if *key == "readonly" && own.is_dir() {
            continue;
        }
        v.push(((*key).into(), PropValue::Bool(attrs & bit != 0)));
    }
    for key in ["created", "modified", "accessed"] {
        if let Some(t) = own_time(own, key) {
            v.push((key.into(), from_time(t)));
        }
    }
    if let Ok(file) = open(path, 0) {
        let mut info = ByHandleFileInformation::default();
        // SAFETY: the handle is open for the duration of the call and `info`
        // is a properly laid out BY_HANDLE_FILE_INFORMATION.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0 {
            let id = (u64::from(info.index_high) << 32) | u64::from(info.index_low);
            v.push(("file_id".into(), PropValue::Text(format!("{:08X}:{id:016X}", info.volume_serial))));
            v.push(("links".into(), PropValue::Int(i64::from(info.links))));
        }
    }
    if slow {
        let (owner, acl) = security(path);
        v.push(("owner".into(), owner.map_or(PropValue::Null, PropValue::Text)));
        v.push(("acl".into(), acl.map_or(PropValue::Null, PropValue::Text)));
    }
    Ok(v)
}

/// The owner's name and a summary of the ACL, one line per entry.
fn security(path: &Path) -> (Option<String>, Option<String>) {
    let name = wide(path);
    let mut owner: *mut c_void = std::ptr::null_mut();
    let mut dacl: *mut c_void = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated; on success the API allocates `sd`,
    // into which `owner` and `dacl` point, and which is freed below.
    let err = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 {
        return (None, None);
    }
    let owner_name = (!owner.is_null()).then(|| account(owner));
    let acl = if dacl.is_null() { Some("Everyone: Full control (no access list)".to_owned()) } else { Some(acl_summary(dacl)) };
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(sd) };
    (owner_name, acl)
}

/// `DOMAIN\name` of a SID, or its `S-1-…` form if it can't be looked up.
fn account(sid: *mut c_void) -> String {
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut name_len, mut domain_len, mut sid_use) = (256u32, 256u32, 0u32);
    // SAFETY: the buffers and their lengths match; `sid` is a valid SID
    // inside a live security descriptor.
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut sid_use,
        )
    } != 0;
    if ok {
        let n = String::from_utf16_lossy(&name[..name_len as usize]);
        let d = String::from_utf16_lossy(&domain[..domain_len as usize]);
        return if d.is_empty() { n } else { format!(r"{d}\{n}") };
    }
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: on success the API allocates `text`, NUL-terminated, freed below.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) != 0 && !text.is_null() {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            return s;
        }
    }
    "(unknown)".into()
}

#[repr(C)]
#[allow(dead_code)]
struct AclHeader {
    revision: u8,
    sbz1: u8,
    size: u16,
    count: u16,
    sbz2: u16,
}

#[repr(C)]
#[allow(dead_code)]
struct AceHeader {
    kind: u8,
    flags: u8,
    size: u16,
}

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const INHERIT_ONLY_ACE: u8 = 0x08;
const INHERITED_ACE: u8 = 0x10;

/// The access a mask gives, in the words of the Security dialog.
fn rights(mut mask: u32) -> &'static str {
    const GENERIC_ALL: u32 = 0x1000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_READ: u32 = 0x8000_0000;
    if mask & GENERIC_ALL != 0 {
        mask |= 0x1F01FF;
    }
    if mask & GENERIC_READ != 0 {
        mask |= 0x120089;
    }
    if mask & GENERIC_WRITE != 0 {
        mask |= 0x120116;
    }
    if mask & GENERIC_EXECUTE != 0 {
        mask |= 0x1200A0;
    }
    let has = |m: u32| mask & m == m;
    if has(0x1F01FF) {
        "Full control"
    } else if has(0x1301BF) {
        "Modify"
    } else if has(0x1200A9) && has(0x100116) {
        "Read & execute, Write"
    } else if has(0x1200A9) {
        "Read & execute"
    } else if has(0x120089) && has(0x100116) {
        "Read, Write"
    } else if has(0x120089) {
        "Read"
    } else if has(0x100116) {
        "Write"
    } else {
        "Special"
    }
}

fn acl_summary(acl: *mut c_void) -> String {
    // SAFETY: `acl` points to a valid ACL inside a live security descriptor.
    let count = unsafe { (*(acl as *const AclHeader)).count };
    let mut lines = Vec::new();
    for i in 0..u32::from(count) {
        let mut ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: `i` is below the ACL's entry count.
        if unsafe { GetAce(acl, i, &mut ace) } == 0 || ace.is_null() {
            continue;
        }
        // SAFETY: GetAce returned a pointer to an ACE, which starts with
        // its header; allowed and denied ACEs continue with a 4-byte mask
        // and the SID.
        let (header, mask, sid) = unsafe {
            let h = &*(ace as *const AceHeader);
            let mask = *((ace as *const u8).add(4) as *const u32);
            (h, mask, (ace as *mut u8).add(8) as *mut c_void)
        };
        if header.flags & INHERIT_ONLY_ACE != 0 {
            continue; // for what is created inside, not for this item
        }
        let what = match header.kind {
            ACCESS_ALLOWED_ACE_TYPE => "Allow",
            ACCESS_DENIED_ACE_TYPE => "Deny",
            _ => continue,
        };
        let inherited = if header.flags & INHERITED_ACE != 0 { " (inherited)" } else { "" };
        lines.push(format!("{what} {}: {}{inherited}", account(sid), rights(mask)));
    }
    if lines.is_empty() {
        "No one has access".into()
    } else {
        lines.join("\n")
    }
}

pub fn apply(path: &Path, own: &fs::Metadata, changes: &Changes) -> io::Result<()> {
    let old = own.file_attributes();
    let mut new = old;
    for (key, bit) in EDITABLE {
        if let Some(PropChange::Set(PropValue::Bool(b))) = changes.get(key) {
            new = if *b { new | bit } else { new & !bit };
        }
    }
    if new != old {
        let settable = new & SETTABLE;
        let w = wide(path);
        // SAFETY: `w` is NUL-terminated.
        if unsafe { SetFileAttributesW(w.as_ptr(), if settable == 0 { NORMAL } else { settable }) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let time = |key: &str| changes.get(key).map(|c| time_for(c, |k| own_time(own, k))).transpose();
    let (created, modified, accessed) = (time("created")?.flatten(), time("modified")?.flatten(), time("accessed")?.flatten());
    if created.is_some() || modified.is_some() || accessed.is_some() {
        let mut times = fs::FileTimes::new();
        if let Some(t) = created {
            times = times.set_created(t);
        }
        if let Some(t) = modified {
            times = times.set_modified(t);
        }
        if let Some(t) = accessed {
            times = times.set_accessed(t);
        }
        open(path, FILE_WRITE_ATTRIBUTES)?.set_times(times)?;
    }
    Ok(())
}

pub fn resolve_principal(_key: &str, _v: &PropValue) -> Result<String, String> {
    Err("Owners are changed in Windows' Security dialog".into())
}

pub fn principals(_kind: &str, _prefix: &str) -> Option<Vec<Principal>> {
    None
}
