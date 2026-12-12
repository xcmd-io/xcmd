//! `copy` and `move`: items of one folder into another.
//!
//! * The destination may be relative to the source folder; it must exist.
//!   A folder is never copied or moved into itself.
//! * First everything is counted, so progress can be shown in bytes.
//! * Files are copied to a hidden temporary name next to the target and
//!   renamed into place when complete, so an existing file is replaced only
//!   by a complete copy, and nothing half-written stays behind when stopped.
//!   Small files use the system's own copy (fastest); files of 8 MB and more
//!   are copied in 1 MB pieces, so progress moves and Stop works inside them.
//!   Modification times and permissions are kept.
//! * Moving is a rename where possible (same drive). Across drives, items
//!   are copied and each source item is deleted only once all of it was
//!   copied.
//! * Name clashes are questions (`exists`): overwrite, skip, keep both
//!   (`report (2).pdf`), overwrite if older. Folders onto folders merge.
//!   Copying an item into its own folder keeps both, without asking.
//! * Symbolic links are copied as links (on Windows creating them may need
//!   a privilege; otherwise it is a question like any other error).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::time::UNIX_EPOCH;

use xcmd_protocol::{ask, code, Choice, ItemInfo, Response};

use crate::job::{display_name, Answer, Cancelled, Job, Outcome};
use crate::{name_rules, send};

/// Files from this size on are copied piece by piece (progress, Stop).
const CHUNKED_FROM: u64 = 8 << 20;
const CHUNK: usize = 1 << 20;

/// Why a transfer ended early.
enum Stop {
    Cancelled,
    /// Ends the request with an `error` (nothing done, e.g. no destination).
    Fail(&'static str, String),
    /// Ends the request with this response.
    Error(Box<Response>),
}

impl From<Cancelled> for Stop {
    fn from(_: Cancelled) -> Self {
        Stop::Cancelled
    }
}

/// What to do about an item already at the target.
enum Decision {
    /// Nothing there: go ahead.
    Free,
    /// Both are folders: copy into it.
    Merge,
    Overwrite,
    Skip,
    /// Use this other target instead.
    KeepBoth(PathBuf),
}

pub struct Request<'a> {
    pub dir: &'a str,
    pub names: &'a [String],
    pub dst: &'a str,
    pub rename_to: Option<&'a str>,
    pub move_items: bool,
}

/// Runs a `copy` or `move` request to the end.
pub fn run(id: u64, req: Request<'_>, cancel: &AtomicBool, answers: Receiver<Answer>) {
    let mut job = Job::new(id, req.dir, cancel, answers);
    let mut slot = None;
    match transfer(&mut job, &req, &mut slot) {
        Ok(()) => job.finish(Ok(())),
        Err(Stop::Cancelled) => job.finish(Err(Cancelled)),
        Err(Stop::Fail(code, message)) => send(&Response::error(id, code, message)),
        Err(Stop::Error(resp)) => send(&resp),
    }
    // Only now may the next operation on the drives start, so it can't end
    // (and say so) before this one.
    drop(slot);
}

/// `slot`: where the place in the drive queue is kept, until the request
/// has sent its final answer.
fn transfer(job: &mut Job<'_>, req: &Request<'_>, slot: &mut Option<crate::queue::Slot>) -> Result<(), Stop> {
    let verb = if req.move_items { "moved" } else { "copied" };
    let dir = job.dir.clone();
    let dst = crate::resolve(req.dst, Some(req.dir)).map_err(|m| Stop::Fail(code::INVALID_PATH, m))?;
    job.done_path = Some(dst.clone());
    let dst = PathBuf::from(dst);
    match fs::metadata(&dst) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(Stop::Fail(code::NOT_FOUND, format!("“{}” is not a folder", dst.display()))),
        Err(_) => return Err(Stop::Fail(code::NOT_FOUND, format!("The folder “{}” does not exist", dst.display()))),
    }
    let rules = name_rules();
    if let Some(n) = req.rename_to {
        if req.names.len() != 1 {
            return Err(Stop::Fail(code::INVALID_NAME, "A new name can only be given for one item".into()));
        }
        rules.check(n).map_err(|m| Stop::Fail(code::INVALID_NAME, m))?;
    }
    for name in req.names {
        if is_inside(&dst, &dir.join(name)) {
            return Err(Stop::Fail(code::INVALID_PATH, format!("“{name}” can't be {verb} into itself")));
        }
    }

    // After earlier operations on the same drives.
    *slot = Some(crate::queue::enter(job, &[&dir, &dst])?);

    // Count first, so progress can be shown as a fraction.
    let (mut items, mut bytes) = (0, 0);
    for name in req.names {
        count(job, &dir.join(name), &mut items, &mut bytes)?;
        job.done = items; // "found so far" while counting
        job.progress(false);
    }
    (job.done, job.total, job.total_bytes) = (0, Some(items), Some(bytes));
    job.progress(true);

    let same_dir = same_path(&dir, &dst);
    for name in req.names {
        job.check_cancel()?;
        let src = dir.join(name);
        if fs::symlink_metadata(&src).is_err() {
            continue; // gone meanwhile
        }
        let mut to = req.rename_to.unwrap_or(name).to_owned();
        if same_dir && rules.same_name(&to, name) {
            if req.move_items {
                // Onto itself: nothing to do, except perhaps a change of case.
                if to != *name {
                    if let Err(e) = fs::rename(&src, dst.join(&to)) {
                        return Err(Stop::Error(Box::new(crate::op_error(job.id, &e, name))));
                    }
                    send(&Response::Item { id: job.id, name: name.clone(), to: Some(to) });
                }
                skip_tree(job, &dst.join(req.rename_to.unwrap_or(name)), false)?;
                continue;
            }
            // A copy next to the original: keep both, without asking.
            to = free_name(&dst, &to);
        }
        let target = dst.join(&to);
        let mut kept = None;
        let outcome = if req.move_items {
            move_tree(job, &src, &target, name, &mut kept)?
        } else {
            copy_tree(job, &src, &target, name, true, &mut kept)?
        };
        if let Some(k) = kept {
            to = k;
        }
        if outcome == Outcome::Done {
            send(&Response::Item { id: job.id, name: name.clone(), to: (to != *name).then_some(to) });
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- copy --

/// Copies `src` (`rel` relative to the request's folder) to `target`.
/// `check`: whether to look for an item already at `target` (else the
/// caller has decided to replace it).
/// `kept`: set to the target's new name when both were kept.
fn copy_tree(job: &mut Job<'_>, src: &Path, target: &Path, rel: &str, check: bool, kept: &mut Option<String>) -> Result<Outcome, Stop> {
    job.check_cancel()?;
    let Some(meta) = read_meta(job, src, rel)? else { return Ok(job.skip()?) };
    job.current = Some(rel.to_owned());
    job.progress(false);
    let mut target = target.to_path_buf();
    let decision = if check { decide(job, &meta, &target, rel)? } else { Decision::Overwrite };
    match decision {
        Decision::Free | Decision::Overwrite => {}
        Decision::Merge => return copy_dir_contents(job, src, &target, rel),
        Decision::Skip => return skip_tree(job, src, true),
        Decision::KeepBoth(other) => {
            *kept = other.file_name().map(|n| n.to_string_lossy().into_owned());
            target = other;
        }
    }
    let ft = meta.file_type();
    if ft.is_symlink() {
        copy_link(job, src, &target, &meta, rel)
    } else if ft.is_dir() {
        loop {
            match fs::create_dir(&target) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => break,
                Err(e) => {
                    if !job.ask_error(rel, "create the folder for", &e)? {
                        return skip_tree(job, src, true);
                    }
                }
            }
        }
        copy_dir_contents(job, src, &target, rel)
    } else {
        copy_file(job, src, &target, &meta, rel)
    }
}

/// Copies what is in folder `src` into existing folder `target`.
fn copy_dir_contents(job: &mut Job<'_>, src: &Path, target: &Path, rel: &str) -> Result<Outcome, Stop> {
    let children = loop {
        match fs::read_dir(src) {
            Ok(rd) => break rd.flatten().map(|de| de.file_name()).collect::<Vec<_>>(),
            Err(e) => {
                if !job.ask_error(rel, "open", &e)? {
                    return skip_tree(job, src, true);
                }
            }
        }
    };
    let mut all = true;
    for child in children {
        let child_rel = format!("{rel}{MAIN_SEPARATOR}{}", child.to_string_lossy());
        if copy_tree(job, &src.join(&child), &target.join(&child), &child_rel, true, &mut None)? == Outcome::Skipped {
            all = false;
        }
    }
    job.done += 1; // the folder itself
    job.progress(false);
    Ok(if all { Outcome::Done } else { Outcome::Skipped })
}

/// Copies one file, retrying or skipping on errors as the user decides.
fn copy_file(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata, rel: &str) -> Result<Outcome, Stop> {
    loop {
        let before = job.bytes;
        match copy_file_once(job, src, target, meta) {
            Ok(()) => {
                job.done += 1;
                job.progress(false);
                return Ok(Outcome::Done);
            }
            Err(CopyError::Cancelled) => return Err(Stop::Cancelled),
            Err(CopyError::Io(e)) => {
                job.bytes = before; // the attempt's bytes don't count
                if !job.ask_error(rel, "copy", &e)? {
                    job.bytes += meta.len();
                    job.done += 1;
                    return Ok(job.skip()?);
                }
            }
        }
    }
}

enum CopyError {
    Cancelled,
    Io(io::Error),
}

impl From<io::Error> for CopyError {
    fn from(e: io::Error) -> Self {
        CopyError::Io(e)
    }
}

/// Copies to a hidden temporary file next to `target`, then renames it into
/// place. The temporary file is removed if anything goes wrong.
fn copy_file_once(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata) -> Result<(), CopyError> {
    let tmp = temp_path(target);
    let result = (|| -> Result<(), CopyError> {
        if meta.len() < CHUNKED_FROM {
            fs::copy(src, &tmp)?;
            job.bytes += meta.len();
            // The system copy keeps times on Windows and macOS, not on Linux.
            if let Ok(m) = meta.modified() {
                let _ = File::options().write(true).open(&tmp).and_then(|f| f.set_modified(m));
            }
        } else {
            let mut input = File::open(src)?;
            let mut output = File::create(&tmp)?;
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
            if let Ok(m) = meta.modified() {
                let _ = output.set_modified(m);
            }
            drop(output);
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        // Replacing a read-only file fails on Windows: the user chose to overwrite it.
        if let Ok(old) = fs::symlink_metadata(target) {
            if old.permissions().readonly() && !old.is_dir() {
                let mut p = old.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = fs::set_permissions(target, p);
            }
        }
        fs::rename(&tmp, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// `dir/name` → `dir/.name.xcmd-part`.
fn temp_path(target: &Path) -> PathBuf {
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    target.with_file_name(format!(".{name}.xcmd-part"))
}

fn copy_link(job: &mut Job<'_>, src: &Path, target: &Path, meta: &fs::Metadata, rel: &str) -> Result<Outcome, Stop> {
    loop {
        let r = fs::read_link(src).and_then(|to| make_link(&to, target, meta));
        match r {
            Ok(()) => {
                (job.done, job.bytes) = (job.done + 1, job.bytes + meta.len());
                return Ok(Outcome::Done);
            }
            Err(e) => {
                if !job.ask_error(rel, "copy the link", &e)? {
                    (job.done, job.bytes) = (job.done + 1, job.bytes + meta.len());
                    return Ok(job.skip()?);
                }
            }
        }
    }
}

#[cfg(unix)]
fn make_link(to: &Path, target: &Path, _: &fs::Metadata) -> io::Result<()> {
    if fs::symlink_metadata(target).is_ok() {
        fs::remove_file(target)?; // overwrite was chosen
    }
    std::os::unix::fs::symlink(to, target)
}

#[cfg(windows)]
fn make_link(to: &Path, target: &Path, meta: &fs::Metadata) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if let Ok(old) = fs::symlink_metadata(target) {
        // Overwrite was chosen (a link to a folder is removed as a folder).
        if old.file_type().is_symlink_dir() { fs::remove_dir(target)? } else { fs::remove_file(target)? }
    }
    if meta.file_type().is_symlink_dir() {
        std::os::windows::fs::symlink_dir(to, target)
    } else {
        std::os::windows::fs::symlink_file(to, target)
    }
}

// ----------------------------------------------------------------- move --

/// Moves `src` to `target`: renamed if possible, else copied and deleted.
fn move_tree(job: &mut Job<'_>, src: &Path, target: &Path, rel: &str, kept: &mut Option<String>) -> Result<Outcome, Stop> {
    job.check_cancel()?;
    let Some(meta) = read_meta(job, src, rel)? else { return Ok(job.skip()?) };
    job.current = Some(rel.to_owned());
    job.progress(false);
    let mut target = target.to_path_buf();
    match decide(job, &meta, &target, rel)? {
        Decision::Free | Decision::Overwrite => {}
        Decision::Skip => return skip_tree(job, src, true),
        Decision::KeepBoth(other) => {
            *kept = other.file_name().map(|n| n.to_string_lossy().into_owned());
            target = other;
        }
        Decision::Merge => {
            // Into an existing folder: item by item, then the empty source.
            let children: Vec<_> = match fs::read_dir(src) {
                Ok(rd) => rd.flatten().map(|de| de.file_name()).collect(),
                Err(e) => {
                    return if job.ask_error(rel, "open", &e)? { move_tree(job, src, &target, rel, kept) } else { skip_tree(job, src, true) };
                }
            };
            let mut all = true;
            for child in children {
                let child_rel = format!("{rel}{MAIN_SEPARATOR}{}", child.to_string_lossy());
                if move_tree(job, &src.join(&child), &target.join(&child), &child_rel, &mut None)? == Outcome::Skipped {
                    all = false;
                }
            }
            job.done += 1;
            if all {
                let _ = fs::remove_dir(src);
            }
            return Ok(if all { Outcome::Done } else { Outcome::Skipped });
        }
    }
    loop {
        match fs::rename(src, &target) {
            Ok(()) => {
                // Instant: count everything in it as done.
                let (mut items, mut bytes) = (0, 0);
                count(job, &target, &mut items, &mut bytes)?;
                job.done += items;
                job.bytes += bytes;
                job.progress(false);
                return Ok(Outcome::Done);
            }
            Err(e) if crosses_devices(&e) => break,
            Err(e) => {
                if !job.ask_error(rel, "move", &e)? {
                    return skip_tree(job, src, true);
                }
            }
        }
    }
    // Another drive: copy, then delete what was copied completely.
    let outcome = copy_tree(job, src, &target, rel, false, &mut None)?;
    if outcome == Outcome::Done {
        let (done, total, bytes, skipped) = (job.done, job.total, job.bytes, job.skipped);
        let deleted = job.delete_tree(src, rel)?;
        // Progress counts the copying only.
        (job.done, job.total, job.bytes) = (done, total, bytes);
        if deleted == Outcome::Skipped {
            job.skipped = skipped + 1;
            return Ok(Outcome::Skipped);
        }
    }
    Ok(outcome)
}

pub(crate) fn crosses_devices(e: &io::Error) -> bool {
    // EXDEV on Unix, ERROR_NOT_SAME_DEVICE on Windows.
    e.raw_os_error() == Some(if cfg!(windows) { 17 } else { 18 })
}

// --------------------------------------------------------------- shared --

/// The item's own metadata (links not followed); None if it should be skipped.
fn read_meta(job: &mut Job<'_>, src: &Path, rel: &str) -> Result<Option<fs::Metadata>, Stop> {
    loop {
        match fs::symlink_metadata(src) {
            Ok(m) => return Ok(Some(m)),
            Err(e) => {
                if !job.ask_error(rel, "read", &e)? {
                    return Ok(None);
                }
            }
        }
    }
}

/// What to do about whatever is at `target` already.
fn decide(job: &mut Job<'_>, src: &fs::Metadata, target: &Path, rel: &str) -> Result<Decision, Stop> {
    let Ok(dst) = fs::symlink_metadata(target) else { return Ok(Decision::Free) };
    let real_dir = |m: &fs::Metadata| m.is_dir() && !m.file_type().is_symlink();
    if real_dir(src) && real_dir(&dst) {
        return Ok(Decision::Merge);
    }
    let name = display_name(rel);
    let same_kind = real_dir(src) == real_dir(&dst);
    let (message, choices) = if same_kind {
        (
            format!("“{name}” already exists in the destination."),
            vec![
                Choice::new("overwrite", "Overwrite"),
                Choice::new("overwrite_older", "Overwrite if older"),
                Choice::new("keep_both", "Keep both"),
                Choice::new("skip", "Skip"),
            ],
        )
    } else {
        let what = if real_dir(&dst) { "folder" } else { "file" };
        (
            format!("The destination has a {what} named “{name}”, so it can't be replaced."),
            vec![Choice::new("keep_both", "Keep both"), Choice::new("skip", "Skip")],
        )
    };
    let answer = job.ask_about(ask::EXISTS, rel, message, choices, Some(info(src)), Some(info(&dst)))?;
    Ok(match answer.as_str() {
        "keep_both" => {
            let parent = target.parent().unwrap_or(Path::new(""));
            let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Decision::KeepBoth(parent.join(free_name(parent, &name)))
        }
        // A remembered "overwrite" never replaces a folder by a file or back.
        "overwrite" if same_kind => Decision::Overwrite,
        "overwrite_older" if same_kind => {
            let older = matches!((mtime(&dst), mtime(src)), (Some(d), Some(s)) if d < s);
            if older {
                Decision::Overwrite
            } else {
                Decision::Skip
            }
        }
        _ => Decision::Skip,
    })
}

/// Skips `path` and everything in it, counting it as done for the progress.
fn skip_tree(job: &mut Job<'_>, path: &Path, count_skip: bool) -> Result<Outcome, Stop> {
    let (mut items, mut bytes) = (0, 0);
    count(job, path, &mut items, &mut bytes)?;
    job.done += items;
    job.bytes += bytes;
    if count_skip {
        Ok(job.skip()?)
    } else {
        job.progress(false);
        Ok(Outcome::Done)
    }
}

/// Items and bytes under `path` (links not followed).
fn count(job: &Job<'_>, path: &Path, items: &mut u64, bytes: &mut u64) -> Result<(), Stop> {
    job.check_cancel()?;
    let Ok(meta) = fs::symlink_metadata(path) else { return Ok(()) };
    *items += 1;
    if meta.is_dir() {
        if let Ok(rd) = fs::read_dir(path) {
            for de in rd.flatten() {
                count(job, &de.path(), items, bytes)?;
            }
        }
    } else {
        *bytes += meta.len();
    }
    Ok(())
}

fn info(m: &fs::Metadata) -> ItemInfo {
    let is_dir = m.is_dir() && !m.file_type().is_symlink();
    ItemInfo { is_dir, size: (!is_dir).then_some(m.len()), modified: mtime(m) }
}

fn mtime(m: &fs::Metadata) -> Option<i64> {
    m.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64)
}

/// A name not yet taken in `dir`: `report.pdf` → `report (2).pdf`, `(3)`…
/// Folders and dot-files keep the whole name before the number.
pub fn free_name(dir: &Path, name: &str) -> String {
    let is_dir = fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_dir());
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2u32..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| fs::symlink_metadata(dir.join(candidate)).is_err())
        .expect("some number is free")
}

/// Is `inner` the folder `outer` or inside it? (Resolving links and case.)
fn is_inside(inner: &Path, outer: &Path) -> bool {
    match (fs::canonicalize(inner), fs::canonicalize(outer)) {
        (Ok(i), Ok(o)) => fs::symlink_metadata(outer).is_ok_and(|m| m.is_dir()) && i.starts_with(&o),
        _ => false,
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}
