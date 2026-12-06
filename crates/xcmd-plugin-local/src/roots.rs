//! `roots`: the places xcmd's drive menu offers. On Windows the drives
//! (`C:\` "Windows", `D:\` "USB Drive", `Z:\` `\\nas\share`…); elsewhere the
//! file system, the home folder and mounted volumes.
//!
//! The list comes in two steps on Windows: first the drives with what can
//! be known at once (the kind of drive), then again with volume labels,
//! which can take a moment to read.

use xcmd_protocol::{ColumnDef, ColumnType, Response};
#[cfg(windows)]
use xcmd_protocol::{DetailItem, Value};

use crate::send;

/// The heading the menu shows over these places.
const GROUP: &str = if cfg!(windows) { "Drives" } else { "Places" };

pub fn run(id: u64) {
    let quick = imp::quick();
    let path = Some(if cfg!(windows) { "" } else { "/" }.to_owned());
    send(&Response::Roots { id, group: GROUP.into(), path: path.clone(), items: quick.clone(), actions: Vec::new() });
    let full = imp::with_labels(quick.clone());
    if full != quick {
        send(&Response::Roots { id, group: GROUP.into(), path, items: full, actions: Vec::new() });
    }
    send(&Response::Done { id, path: None, parent: None, name: None });
}

/// The columns of the top level (`""`), which on Windows lists the drives.
/// Only Type is sent with them: it needs no access to the drive. Label and
/// space are lazy, read for the drives on screen (a network drive that is
/// gone can take a while to answer).
pub fn columns() -> Vec<ColumnDef> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let sized = |w: f32, c: ColumnDef| ColumnDef { width: Some(w), ..c };
    let lazy = |c: ColumnDef| ColumnDef { lazy: true, folders: true, ..c };
    vec![
        ColumnDef::new("name", "Name", ColumnType::Name),
        sized(140.0, lazy(ColumnDef::new("label", "Label", ColumnType::Text))),
        sized(110.0, ColumnDef::new("type", "Type", ColumnType::Text)),
        sized(80.0, lazy(ColumnDef::new("total", "Size", ColumnType::Size))),
        sized(80.0, lazy(ColumnDef::new("free", "Free", ColumnType::Size))),
    ]
}

/// The drives as the top level lists them, each with its inline value
/// (Type).
#[cfg(windows)]
pub fn drives() -> Vec<(String, Vec<Value>)> {
    imp::quick().into_iter().map(|r| (r.path, vec![Value::Text(imp::kind_name(r.kind.as_deref()).into())])).collect()
}

/// The lazy columns (`keys`) of drives `names`, each drive read on a thread
/// of its own and given to `each` as soon as it's read, so a slow drive
/// holds back no other.
#[cfg(windows)]
pub fn drive_details(names: &[String], keys: &[String], mut each: impl FnMut(DetailItem)) {
    let kinds: std::collections::HashMap<String, Option<String>> =
        imp::quick().into_iter().map(|r| (r.path, r.kind)).collect();
    let want = |k: &str| keys.iter().any(|w| w == k);
    let (label, space) = (want("label"), want("total") || want("free"));
    let (tx, rx) = std::sync::mpsc::channel();
    for name in names {
        let (tx, name) = (tx.clone(), name.clone());
        let kind = kinds.get(&name).cloned().flatten();
        std::thread::spawn(move || {
            let d = imp::detail(&name, kind.as_deref(), label, space);
            let _ = tx.send((name, d));
        });
    }
    drop(tx);
    for (name, d) in rx {
        let size = |v: Option<u64>| v.map_or(Value::Null, |n| Value::Int(n as i64));
        let mut values = Vec::new();
        // Every key asked for is answered (null if unknown), so it isn't
        // asked for again.
        for key in keys {
            let v = match key.as_str() {
                "label" => d.label.clone().filter(|s| !s.is_empty()).map_or(Value::Null, Value::Text),
                "total" => size(d.total),
                "free" => size(d.free),
                _ => Value::Null,
            };
            values.push((key.clone(), v));
        }
        each(DetailItem { name, values });
    }
}

#[cfg(windows)]
mod imp {
    use std::ptr::null_mut;

    use xcmd_protocol::{root, Root};

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    /// No "insert a disk" window for an empty card reader.
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_name_len: u32,
        ) -> i32;
        fn SetThreadErrorMode(mode: u32, old: *mut u32) -> i32;
        fn GetDiskFreeSpaceExW(dir: *const u16, free_to_caller: *mut u64, total: *mut u64, total_free: *mut u64) -> i32;
    }

    #[link(name = "mpr")]
    extern "system" {
        fn WNetGetConnectionW(local: *const u16, remote: *mut u16, len: *mut u32) -> u32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// The drives, each with its kind and a description of that kind (as
    /// Explorer says it), which needs no access to the drive itself.
    pub fn quick() -> Vec<Root> {
        crate::windows::drives()
            .into_iter()
            .map(|path| {
                // SAFETY: a NUL-terminated string that outlives the call.
                let kind = unsafe { GetDriveTypeW(wide(&path).as_ptr()) };
                let (kind, label) = match kind {
                    DRIVE_REMOVABLE => (root::REMOVABLE, "Removable Disk"),
                    DRIVE_REMOTE => (root::NETWORK, "Network Drive"),
                    DRIVE_CDROM => (root::OPTICAL, "CD Drive"),
                    _ => (root::DRIVE, "Local Disk"),
                };
                // Named as its tab will be: `C:\`.
                Root { label: Some(label.to_owned()), ..Root::new(path.clone(), path, kind) }
            })
            .collect()
    }

    /// The same with volume labels (`Windows`), and for network drives the
    /// share they connect to (`\\nas\share`). CD drives are left alone:
    /// reading their label can spin up the disc.
    pub fn with_labels(mut roots: Vec<Root>) -> Vec<Root> {
        // SAFETY: only changes how this thread reports critical errors.
        unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, null_mut()) };
        for r in &mut roots {
            let label = match r.kind.as_deref() {
                Some(root::OPTICAL) => None,
                Some(root::NETWORK) => share(r.path.trim_end_matches('\\')),
                _ => volume_label(&r.path),
            };
            if let Some(l) = label.filter(|l| !l.is_empty()) {
                r.label = Some(l);
            }
        }
        roots
    }

    /// A kind of drive as Explorer names it.
    pub fn kind_name(kind: Option<&str>) -> &'static str {
        match kind {
            Some(root::REMOVABLE) => "Removable Disk",
            Some(root::NETWORK) => "Network Drive",
            Some(root::OPTICAL) => "CD Drive",
            _ => "Local Disk",
        }
    }

    #[derive(Default)]
    pub struct Details {
        pub label: Option<String>,
        pub free: Option<u64>,
        pub total: Option<u64>,
    }

    /// Drive `path`'s label and space (only what's asked for). CD drives
    /// are left alone: reading them can spin up the disc.
    pub fn detail(path: &str, kind: Option<&str>, label: bool, space: bool) -> Details {
        if kind == Some(root::OPTICAL) {
            return Details::default();
        }
        // SAFETY: only changes how this thread reports critical errors.
        unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, null_mut()) };
        let label = label.then(|| match kind {
            Some(root::NETWORK) => share(path.trim_end_matches('\\')),
            _ => volume_label(path),
        }).flatten();
        let space = space.then(|| disk_space(path)).flatten();
        Details { label, free: space.map(|s| s.0), total: space.map(|s| s.1) }
    }

    /// Free bytes (for this user) and the size of the drive.
    fn disk_space(path: &str) -> Option<(u64, u64)> {
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: the outputs are valid; the last may be null.
        let ok = unsafe { GetDiskFreeSpaceExW(wide(path).as_ptr(), &mut free, &mut total, null_mut()) };
        (ok != 0).then_some((free, total))
    }

    fn volume_label(path: &str) -> Option<String> {
        let mut name = [0u16; 261];
        // SAFETY: the buffer's length is passed; the other outputs may be null.
        let ok = unsafe {
            GetVolumeInformationW(
                wide(path).as_ptr(),
                name.as_mut_ptr(),
                name.len() as u32,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                0,
            )
        };
        (ok != 0).then(|| from_wide(&name))
    }

    /// The share a network drive (`Z:`) connects to.
    fn share(drive: &str) -> Option<String> {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `len` holds the buffer's length in characters.
        let err = unsafe { WNetGetConnectionW(wide(drive).as_ptr(), buf.as_mut_ptr(), &mut len) };
        (err == 0).then(|| from_wide(&buf))
    }
}

#[cfg(unix)]
mod imp {
    use std::path::Path;

    use xcmd_protocol::{root, Root};

    /// The file system, the home folder, and mounted volumes: on Linux what
    /// is mounted under /media, /run/media and /mnt; on macOS the volumes
    /// in /Volumes (but not the start-up disk, which is `/`).
    pub fn quick() -> Vec<Root> {
        let mut roots = vec![Root { label: Some("File system".into()), ..Root::new("/", "/", root::ROOT) }];
        let home = crate::home_dir();
        if home != "/" {
            roots.push(Root::new(home, "Home", root::HOME));
        }
        roots.extend(volumes());
        roots
    }

    pub fn with_labels(roots: Vec<Root>) -> Vec<Root> {
        roots
    }

    fn volume(path: String) -> Root {
        let name = Path::new(&path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
        let kind = if path.starts_with("/mnt/") { root::DRIVE } else { root::REMOVABLE };
        Root { label: Some(path.clone()), ..Root::new(path, name, kind) }
    }

    #[cfg(target_os = "macos")]
    fn volumes() -> Vec<Root> {
        let Ok(dir) = std::fs::read_dir("/Volumes") else { return Vec::new() };
        let mut paths: Vec<String> = dir
            .flatten()
            .filter(|e| std::fs::canonicalize(e.path()).map_or(true, |p| p != Path::new("/")))
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        paths.sort();
        paths.into_iter().map(|p| Root { kind: Some(root::DRIVE.into()), ..volume(p) }).collect()
    }

    #[cfg(not(target_os = "macos"))]
    fn volumes() -> Vec<Root> {
        let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else { return Vec::new() };
        let mut paths = mount_points(&mounts);
        paths.sort();
        paths.dedup();
        paths.into_iter().map(volume).collect()
    }

    /// The mount points in `/proc/self/mounts` worth offering.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(super) fn mount_points(mounts: &str) -> Vec<String> {
        mounts
            .lines()
            .filter_map(|l| l.split_whitespace().nth(1))
            .map(unescape)
            .filter(|p| ["/media/", "/run/media/", "/mnt/"].iter().any(|top| p.starts_with(top)))
            .collect()
    }

    /// Spaces and the like are written as `\040` (octal) in the mounts file.
    fn unescape(field: &str) -> String {
        let b = field.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
                out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
                i += 4;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use xcmd_protocol::{root, Root};

    pub fn quick() -> Vec<Root> {
        vec![Root::new(crate::home_dir(), "Home", root::HOME)]
    }

    pub fn with_labels(roots: Vec<Root>) -> Vec<Root> {
        roots
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    #[test]
    fn mounted_volumes() {
        let mounts = "/dev/sda2 / ext4 rw 0 0\n\
                      proc /proc proc rw 0 0\n\
                      /dev/sdb1 /media/me/USB\\040STICK vfat rw 0 0\n\
                      /dev/sdc1 /mnt/backup ext4 rw 0 0\n\
                      tmpfs /run/user/1000 tmpfs rw 0 0\n";
        assert_eq!(super::imp::mount_points(mounts), ["/media/me/USB STICK", "/mnt/backup"]);
    }
}
