//! What copying takes along besides a file's bytes, by the means of each
//! system: attributes and alternate data streams on Windows, extended
//! attributes (Finder's tags), Hidden and access lists on macOS, times and
//! permissions everywhere. The copying around it (names in the way,
//! questions, folders) is in [`crate::transfer`].

use std::fs;
use std::io;
use std::path::Path;

use crate::job::Job;

/// How big the pieces are that files are copied in, outside Windows.
#[cfg(not(windows))]
const CHUNK: usize = 1 << 20;
/// Files from this size on are copied piece by piece (progress, Stop); the
/// others by the system's own copy.
#[cfg(not(windows))]
const CHUNKED_FROM: u64 = 8 << 20;

pub enum CopyError {
    Cancelled,
    /// The file is encrypted, and can't be where it goes (Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    CannotEncrypt,
    Io(io::Error),
}

impl From<io::Error> for CopyError {
    fn from(e: io::Error) -> Self {
        CopyError::Io(e)
    }
}

/// Copies file `src` (`meta`) to `target`, with all that belongs to it,
/// counting its bytes in `job`. `decrypt`: an encrypted file may lose its
/// encryption (Windows). When it fails, part of `target` may be there.
#[cfg(windows)]
pub fn copy_file(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata, decrypt: bool) -> Result<(), CopyError> {
    windows::copy_file(job, src, target, meta, decrypt)
}

#[cfg(not(windows))]
pub fn copy_file(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata, _decrypt: bool) -> Result<(), CopyError> {
    use std::io::{Read, Write};
    if meta.len() < CHUNKED_FROM {
        fs::copy(src, target)?;
        job.bytes += meta.len();
        // The system copy keeps times on macOS, not on Linux.
        if let Ok(m) = meta.modified() {
            let _ = fs::File::options().write(true).open(target).and_then(|f| f.set_modified(m));
        }
        return Ok(());
    }
    let mut input = fs::File::open(src)?;
    let mut output = fs::File::create(target)?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        if job.check_cancel().is_err() {
            return Err(CopyError::Cancelled);
        }
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        job.bytes += n as u64;
        job.progress(false);
    }
    output.flush()?;
    #[cfg(target_os = "macos")]
    macos::copy_metadata(src, target, meta);
    if let Ok(m) = meta.modified() {
        let _ = output.set_modified(m);
    }
    drop(output);
    let _ = fs::set_permissions(target, meta.permissions());
    Ok(())
}

/// Gives folder `target`, just made and filled, what `src` (`meta`) has
/// besides its contents. Best effort, as the target's file system may not
/// know of it.
pub fn finish_folder(src: &Path, target: &Path, meta: &fs::Metadata) {
    #[cfg(windows)]
    {
        let _ = src;
        windows::finish_folder(target, meta);
    }
    #[cfg(target_os = "macos")]
    macos::copy_metadata(src, target, meta);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = src;
        // The time first: the permissions may not let the folder be opened.
        if let Ok(m) = meta.modified() {
            let _ = fs::File::open(target).and_then(|f| f.set_modified(m));
        }
        // (The set-group-ID bit is the target's own, from the folder it is in.)
        if let Ok(own) = fs::metadata(target) {
            let mode = (own.permissions().mode() & 0o7000) | (meta.permissions().mode() & 0o777);
            let _ = fs::set_permissions(target, fs::Permissions::from_mode(mode));
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CString;
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Extended attributes, access lists and the Hidden flag. Best effort.
    /// (Not Locked: what is locked can't be renamed into its place.)
    pub fn copy_metadata(src: &Path, target: &Path, meta: &std::fs::Metadata) {
        let c = |path: &Path| CString::new(path.as_os_str().as_bytes());
        if let (Ok(src), Ok(target)) = (c(src), c(target)) {
            unsafe {
                libc::copyfile(src.as_ptr(), target.as_ptr(), std::ptr::null_mut(), libc::COPYFILE_XATTR | libc::COPYFILE_ACL);
                if meta.st_flags() & libc::UF_HIDDEN != 0 {
                    libc::chflags(target.as_ptr(), libc::UF_HIDDEN);
                }
            }
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    use super::CopyError;
    use crate::job::Job;
    use crate::props::wide;

    const PROGRESS_CONTINUE: u32 = 0;
    const PROGRESS_CANCEL: u32 = 1;
    const COPY_FILE_ALLOW_DECRYPTED_DESTINATION: u32 = 0x8;
    const ERROR_ENCRYPTION_FAILED: i32 = 6000;

    const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;

    /// Sizes and offsets are LARGE_INTEGERs.
    type Progress = unsafe extern "system" fn(i64, i64, i64, i64, u32, u32, *mut c_void, *mut c_void, *mut c_void) -> u32;

    #[link(name = "kernel32")]
    extern "system" {
        fn CopyFileExW(from: *const u16, to: *const u16, progress: Option<Progress>, data: *mut c_void, cancel: *mut i32, flags: u32) -> i32;
        fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    }

    struct State<'a, 'j> {
        job: &'a mut Job<'j>,
        /// `job.bytes` before this file, and the file's size.
        before: u64,
        size: u64,
        cancelled: bool,
    }

    /// Told as the file is copied, once per piece.
    unsafe extern "system" fn told(_: i64, copied: i64, _: i64, _: i64, _: u32, _: u32, _: *mut c_void, _: *mut c_void, data: *mut c_void) -> u32 {
        let state = unsafe { &mut *data.cast::<State<'_, '_>>() };
        if state.job.check_cancel().is_err() {
            state.cancelled = true;
            return PROGRESS_CANCEL;
        }
        // (Its other streams count here, but not in the operation's total.)
        state.job.bytes = state.before + u64::try_from(copied).unwrap_or(0).min(state.size);
        state.job.progress(false);
        PROGRESS_CONTINUE
    }

    /// Windows' own copy: it takes along attributes, times and streams.
    pub fn copy_file(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata, decrypt: bool) -> Result<(), CopyError> {
        let (from, to) = (wide(src), wide(target));
        let mut state = State { before: job.bytes, size: meta.len(), cancelled: false, job };
        let flags = if decrypt { COPY_FILE_ALLOW_DECRYPTED_DESTINATION } else { 0 };
        let done = unsafe { CopyFileExW(from.as_ptr(), to.as_ptr(), Some(told), (&raw mut state).cast(), std::ptr::null_mut(), flags) };
        if done == 0 {
            let error = io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                _ if state.cancelled => CopyError::Cancelled,
                Some(ERROR_ENCRYPTION_FAILED) if !decrypt => CopyError::CannotEncrypt,
                _ => CopyError::Io(error),
            });
        }
        state.job.bytes = state.before + state.size;
        Ok(())
    }

    pub fn finish_folder(target: &Path, meta: &fs::Metadata) {
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        if let Ok(m) = meta.modified() {
            let folder = fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(target);
            let _ = folder.and_then(|f| f.set_modified(m));
        }
        // (Read-only or System on a folder: it has an icon of its own.)
        let kept = FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
        let attributes = meta.file_attributes() & kept;
        if attributes != 0 {
            unsafe { SetFileAttributesW(wide(target).as_ptr(), attributes) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    #[test]
    fn counts_bytes_and_stops_inside_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let (src, target) = (dir.path().join("big"), dir.path().join("copy"));
        let size = (9 << 20) + 17;
        fs::File::create(&src).unwrap().set_len(size).unwrap();
        let meta = fs::metadata(&src).unwrap();
        let folder = dir.path().to_str().unwrap();
        for stop in [false, true] {
            let (_answers, answered) = mpsc::channel();
            let cancel = AtomicBool::new(stop);
            let mut job = Job::new(1, folder, &cancel, answered);
            job.bytes = 5;
            let result = copy_file(&mut job, &src, &target, &meta, false);
            if stop {
                assert!(matches!(result, Err(CopyError::Cancelled)));
            } else {
                assert!(result.is_ok());
                assert_eq!((job.bytes, fs::metadata(&target).unwrap().len()), (5 + size, size));
                fs::remove_file(&target).unwrap();
            }
        }
    }
}
