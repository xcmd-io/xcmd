//! Moving items to the trash, the way each system's own file manager does.
//!
//! * **Windows:** the Recycle Bin, through the shell (`SHFileOperationW` with
//!   undo allowed), so Explorer can restore the item. Only local fixed
//!   drives have one; network, removable and optical drives don't.
//! * **Linux and other Unixes:** the freedesktop.org trash, used by GNOME,
//!   KDE and others: `~/.local/share/Trash` for items on the home volume,
//!   `.Trash-<uid>` at the top of other volumes. A `.trashinfo` file records
//!   where the item came from, so file managers can restore it.
//! * **macOS:** `~/.Trash`, for items on the home volume. (Finder's "Put
//!   Back" needs Finder's own records, which only Finder writes.)

use std::io;
use std::path::Path;

/// What the trash is called on this system, for messages.
pub const NAME: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };

/// Can `path` be moved to the trash? If not, deleting it is permanent.
pub fn available(path: &Path) -> bool {
    imp::available(path)
}

/// Moves `path` (and everything in it) to the trash.
pub fn move_to_trash(path: &Path) -> io::Result<()> {
    imp::move_to_trash(path)
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::path::Path;

    /// As in `shellapi.h`: natural alignment on 64-bit Windows, packed on 32-bit.
    #[cfg_attr(target_pointer_width = "64", repr(C))]
    #[cfg_attr(not(target_pointer_width = "64"), repr(C, packed(1)))]
    #[allow(non_snake_case, clippy::upper_case_acronyms)]
    struct SHFILEOPSTRUCTW {
        hwnd: isize,
        wFunc: u32,
        pFrom: *const u16,
        pTo: *const u16,
        fFlags: u16,
        fAnyOperationsAborted: i32,
        hNameMappings: *mut c_void,
        lpszProgressTitle: *const u16,
    }

    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;
    /// Warn (instead of silently deleting permanently) when an item is too
    /// big for the Recycle Bin.
    const FOF_WANTNUKEWARNING: u16 = 0x4000;

    const DRIVE_FIXED: u32 = 3;

    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(op: *mut SHFILEOPSTRUCTW) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    fn wide(s: &str, extra_nuls: usize) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::repeat(0).take(1 + extra_nuls)).collect()
    }

    pub fn available(path: &Path) -> bool {
        // `C:\…` → `C:\`; UNC paths (`\\server\share`) have no Recycle Bin.
        let s = path.to_string_lossy();
        let b = s.as_bytes();
        if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
            return false;
        }
        let root = wide(&format!("{}:\\", b[0] as char), 0);
        // SAFETY: `root` is a NUL-terminated wide string.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
    }

    pub fn move_to_trash(path: &Path) -> io::Result<()> {
        // The shell wants a full path without `\\?\`, ending in two NULs.
        let mut s = path.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_owned();
        }
        let from = wide(&s, 1);
        let mut op = SHFILEOPSTRUCTW {
            hwnd: 0,
            wFunc: FO_DELETE,
            pFrom: from.as_ptr(),
            pTo: std::ptr::null(),
            fFlags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING,
            fAnyOperationsAborted: 0,
            hNameMappings: std::ptr::null_mut(),
            lpszProgressTitle: std::ptr::null(),
        };
        // SAFETY: `op` is fully initialised and `from` outlives the call.
        let r = unsafe { SHFileOperationW(&mut op) };
        if r != 0 {
            return Err(io::Error::other(format!("the Recycle Bin refused it (error {r:#x})")));
        }
        if op.fAnyOperationsAborted != 0 {
            return Err(io::Error::other("it was not moved to the Recycle Bin"));
        }
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    //! The freedesktop.org Trash specification, version 1.0.

    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    extern "C" {
        fn getuid() -> u32;
    }

    fn uid() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { getuid() }
    }

    /// `$XDG_DATA_HOME/Trash`, by default `~/.local/share/Trash`.
    fn home_trash() -> Option<PathBuf> {
        let data = match std::env::var_os("XDG_DATA_HOME") {
            Some(d) if !d.is_empty() => PathBuf::from(d),
            _ => PathBuf::from(std::env::var_os("HOME")?).join(".local").join("share"),
        };
        Some(data.join("Trash"))
    }

    /// Device of `p`, or of its nearest existing ancestor.
    fn device(p: &Path) -> Option<u64> {
        p.ancestors().find_map(|a| fs::symlink_metadata(a).ok()).map(|m| m.dev())
    }

    /// The top of the volume `p` is on.
    fn mount_point(p: &Path) -> Option<PathBuf> {
        let dev = device(p)?;
        let mut top = p.to_path_buf();
        while let Some(parent) = top.parent() {
            if device(parent) != Some(dev) {
                break;
            }
            top = parent.to_path_buf();
        }
        Some(top)
    }

    /// Where an item at `path` goes, and the folder its `Path=` is relative
    /// to (None: absolute).
    fn trash_for(path: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
        let parent = path.parent()?;
        let dev = device(parent)?;
        if let Some(home) = home_trash() {
            if device(&home) == Some(dev) {
                return Some((home, None));
            }
        }
        let top = mount_point(parent)?;
        // `$top/.Trash/$uid` if the admin made `$top/.Trash` (sticky, not a link)…
        let shared = top.join(".Trash");
        if let Ok(m) = fs::symlink_metadata(&shared) {
            if m.is_dir() && m.permissions().mode() & 0o1000 != 0 {
                return Some((shared.join(uid().to_string()), Some(top)));
            }
        }
        // …else `$top/.Trash-$uid`.
        Some((top.join(format!(".Trash-{}", uid())), Some(top)))
    }

    fn make_dirs(trash: &Path) -> io::Result<()> {
        for sub in ["files", "info"] {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(trash.join(sub))?;
        }
        Ok(())
    }

    pub fn available(path: &Path) -> bool {
        trash_for(path).is_some_and(|(t, _)| make_dirs(&t).is_ok() && device(&t) == path.parent().and_then(device))
    }

    pub fn move_to_trash(path: &Path) -> io::Result<()> {
        let (trash, relative_to) = trash_for(path).ok_or_else(|| io::Error::other("no trash for this item"))?;
        make_dirs(&trash)?;
        let name = path.file_name().ok_or_else(|| io::Error::other("no name"))?.to_string_lossy().into_owned();
        let original = match &relative_to {
            Some(top) => path.strip_prefix(top).unwrap_or(path).to_path_buf(),
            None => path.to_path_buf(),
        };
        let info = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            encode(&original.to_string_lossy()),
            now_iso8601()
        );
        // Reserve a free name by creating its .trashinfo (atomically), then move.
        for n in 1u32.. {
            let candidate = if n == 1 { name.clone() } else { numbered(&name, n) };
            let info_path = trash.join("info").join(format!("{candidate}.trashinfo"));
            let mut f = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info_path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            let target = trash.join("files").join(&candidate);
            if fs::symlink_metadata(&target).is_ok() {
                drop(f);
                let _ = fs::remove_file(&info_path); // a stray file without info; leave it
                continue;
            }
            f.write_all(info.as_bytes())?;
            drop(f);
            return fs::rename(path, &target).inspect_err(|_| {
                let _ = fs::remove_file(&info_path);
            });
        }
        unreachable!()
    }

    /// `report.pdf` → `report.2.pdf`, `notes` → `notes.2`.
    fn numbered(name: &str, n: u32) -> String {
        match name.rfind('.') {
            Some(i) if i > 0 => format!("{}.{n}{}", &name[..i], &name[i..]),
            _ => format!("{name}.{n}"),
        }
    }

    /// Percent-encodes a path as the spec asks (RFC 3986, `/` kept).
    pub(super) fn encode(p: &str) -> String {
        let mut out = String::with_capacity(p.len());
        for b in p.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// Now as `YYYY-MM-DDThh:mm:ss`. (The spec asks for local time; without
    /// a time zone database this is UTC, which file managers show fine.)
    fn now_iso8601() -> String {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn names_and_encoding() {
            assert_eq!(super::numbered("report.pdf", 2), "report.2.pdf");
            assert_eq!(super::numbered("notes", 3), "notes.3");
            assert_eq!(super::numbered(".bashrc", 2), ".bashrc.2");
            assert_eq!(super::encode("/home/me/a b/č.txt"), "/home/me/a%20b/%C4%8D.txt");
            let now = super::now_iso8601();
            assert_eq!(now.len(), 19, "{now}");
            assert_eq!(&now[10..11], "T");
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    fn trash() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("HOME")?).join(".Trash"))
    }

    pub fn available(path: &Path) -> bool {
        let dev = |p: &Path| fs::symlink_metadata(p).ok().map(|m| m.dev());
        match (trash(), path.parent()) {
            (Some(t), Some(parent)) => dev(&t).is_some() && dev(&t) == dev(parent),
            _ => false,
        }
    }

    pub fn move_to_trash(path: &Path) -> io::Result<()> {
        let trash = trash().ok_or_else(|| io::Error::other("no trash"))?;
        let name = path.file_name().ok_or_else(|| io::Error::other("no name"))?.to_string_lossy().into_owned();
        // Finder's style for duplicates: "report 2.pdf".
        for n in 1u32.. {
            let candidate = match (n, name.rfind('.')) {
                (1, _) => name.clone(),
                (n, Some(i)) if i > 0 => format!("{} {n}{}", &name[..i], &name[i..]),
                (n, _) => format!("{name} {n}"),
            };
            let target = trash.join(candidate);
            if fs::symlink_metadata(&target).is_err() {
                return fs::rename(path, target);
            }
        }
        unreachable!()
    }
}
