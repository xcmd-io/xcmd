//! The batches of Multi-rename, written down as they run, so they can be
//! undone, also after xcmd closed or crashed in the middle of one.
//!
//! `multi-rename.log`, next to the settings, holds the last [`KEEP`]
//! batches as JSON lines. A batch's plan is written before its first step,
//! then a line for each step done, then how it ended:
//!
//! ```text
//! {"batch":17,"time":1764795600,"plugin":"local","path":"C:\\Photos","steps":[["a.jpg","b.jpg"]]}
//! {"batch":17,"done":0}
//! {"batch":17,"end":"done"}
//! ```
//!
//! Steps added later (putting a temporary name right after a stop) are
//! `{"batch":17,"add":["from","to"]}`. A batch with no `end` was interrupted. Undoing a batch renames back
//! what it did, temporary names included (see [`LoggedBatch::undo_rows`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xcmd_protocol::json::{self, Json};

use super::plan::{self, Step};

/// How many batches are kept.
pub const KEEP: usize = 10;

/// The log's file name (in the settings folder).
pub const FILE_NAME: &str = "multi-rename.log";

/// How a batch ended.
pub mod end {
    pub const DONE: &str = "done";
    pub const STOPPED: &str = "stopped";
    pub const ERROR: &str = "error";
}

/// A batch as read back from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedBatch {
    pub id: u64,
    /// When it started (Unix seconds).
    pub time: i64,
    /// The plugin's key (`local`, an SFTP plugin's…).
    pub plugin: String,
    /// The folder.
    pub path: String,
    pub steps: Vec<Step>,
    pub done: Vec<bool>,
    /// How it ended; `None`: interrupted.
    pub end: Option<String>,
    /// It undid batch number n.
    pub undo_of: Option<u64>,
}

impl LoggedBatch {
    pub fn interrupted(&self) -> bool {
        self.end.is_none()
    }

    pub fn done_count(&self) -> usize {
        self.done.iter().filter(|&&d| d).count()
    }

    /// What undoing it renames: (name now, name before the batch) of each
    /// item it renamed, in the order of the steps. A temporary name left by
    /// an interrupted batch goes back to the item's name before.
    pub fn undo_rows(&self) -> Vec<(String, String)> {
        // Each name now → the name it had before the batch.
        let mut now: Vec<(String, String)> = Vec::new();
        for (s, _) in self.steps.iter().zip(&self.done).filter(|(_, &d)| d) {
            let before = match now.iter().position(|(n, _)| *n == s.from) {
                Some(i) => now.remove(i).1,
                None => s.from.clone(),
            };
            now.push((s.to.clone(), before));
        }
        now.retain(|(n, b)| n != b);
        now
    }

    /// Words for the list of batches: "148 items in C:\Photos".
    pub fn summary(&self) -> String {
        let n = self.undo_rows().len();
        let items = if n == 1 { "1 item".to_owned() } else { format!("{n} items") };
        format!("{items} in {}", self.path)
    }
}

/// Batches running in this process: the log is not rewritten (to drop old
/// batches) while one of them still writes to it.
static WRITERS: AtomicUsize = AtomicUsize::new(0);

/// Reads the log at `path` (none: no batches). Lines that can't be read are
/// skipped. Oldest first.
pub fn read(path: &Path) -> Vec<LoggedBatch> {
    let Ok(f) = File::open(path) else { return Vec::new() };
    let mut batches: Vec<LoggedBatch> = Vec::new();
    for line in BufReader::new(f).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = json::parse(&line) else { continue };
        let Some(id) = v.get("batch").and_then(Json::as_u64) else { continue };
        if let Some(steps) = v.get("steps").and_then(Json::as_array) {
            let steps: Vec<Step> = steps
                .iter()
                .filter_map(|s| match s.as_array()? {
                    [a, b] => Some(Step::new(a.as_str()?, b.as_str()?)),
                    _ => None,
                })
                .collect();
            batches.retain(|b| b.id != id);
            batches.push(LoggedBatch {
                id,
                time: v.get("time").and_then(Json::as_i64).unwrap_or(0),
                plugin: v.get("plugin").and_then(Json::as_str).unwrap_or_default().to_owned(),
                path: v.get("path").and_then(Json::as_str).unwrap_or_default().to_owned(),
                done: vec![false; steps.len()],
                steps,
                end: None,
                undo_of: v.get("undo_of").and_then(Json::as_u64),
            });
            continue;
        }
        let Some(b) = batches.iter_mut().find(|b| b.id == id) else { continue };
        if let Some([from, to]) = v.get("add").and_then(Json::as_array) {
            if let (Some(from), Some(to)) = (from.as_str(), to.as_str()) {
                b.steps.push(Step::new(from, to));
                b.done.push(false);
            }
        } else if let Some(i) = v.get("done").and_then(Json::as_u64) {
            if let Some(d) = b.done.get_mut(i as usize) {
                *d = true;
            }
        } else if let Some(e) = v.get("end").and_then(Json::as_str) {
            b.end = Some(e.to_owned());
        }
    }
    batches
}

/// Writes one batch to the log as it runs.
pub struct Writer {
    file: File,
    pub id: u64,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn line(file: &mut File, v: &Json) -> io::Result<()> {
    let mut s = v.to_string();
    s.push('\n');
    file.write_all(s.as_bytes())?;
    file.flush()
}

fn obj(members: Vec<(&str, Json)>) -> Json {
    Json::Obj(members.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// Starts batch `steps` in folder `dir` of plugin `plugin` in the log at
/// `path`: writes its plan. `undo_of`: the batch it undoes.
pub fn begin(path: &Path, plugin: &str, dir: &str, steps: &[Step], undo_of: Option<u64>) -> io::Result<Writer> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let old = read(path);
    let id = old.iter().map(|b| b.id).max().unwrap_or(0) + 1;
    // Only the last batches stay: the file is written anew without the
    // oldest, unless a batch still writes to it.
    if old.len() >= KEEP && WRITERS.load(Ordering::SeqCst) == 0 {
        rewrite(path, &old[old.len() + 1 - KEEP..])?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let steps_json = Json::Arr(steps.iter().map(|s| Json::Arr(vec![Json::Str(s.from.clone()), Json::Str(s.to.clone())])).collect());
    let mut members = vec![
        ("batch", Json::Int(id as i64)),
        ("time", Json::Int(now())),
        ("plugin", Json::Str(plugin.to_owned())),
        ("path", Json::Str(dir.to_owned())),
    ];
    if let Some(u) = undo_of {
        members.push(("undo_of", Json::Int(u as i64)));
    }
    members.push(("steps", steps_json));
    line(&mut file, &obj(members))?;
    file.sync_data()?;
    WRITERS.fetch_add(1, Ordering::SeqCst);
    Ok(Writer { file, id })
}

/// Writes `batches` as the whole log (through a temporary file).
fn rewrite(path: &Path, batches: &[LoggedBatch]) -> io::Result<()> {
    let tmp: PathBuf = path.with_extension("log.tmp");
    {
        let mut f = File::create(&tmp)?;
        for b in batches {
            let steps = Json::Arr(b.steps.iter().map(|s| Json::Arr(vec![Json::Str(s.from.clone()), Json::Str(s.to.clone())])).collect());
            let mut members = vec![
                ("batch", Json::Int(b.id as i64)),
                ("time", Json::Int(b.time)),
                ("plugin", Json::Str(b.plugin.clone())),
                ("path", Json::Str(b.path.clone())),
            ];
            if let Some(u) = b.undo_of {
                members.push(("undo_of", Json::Int(u as i64)));
            }
            members.push(("steps", steps));
            line(&mut f, &obj(members))?;
            for (i, _) in b.done.iter().enumerate().filter(|(_, &d)| d) {
                line(&mut f, &obj(vec![("batch", Json::Int(b.id as i64)), ("done", Json::Int(i as i64))]))?;
            }
            if let Some(e) = &b.end {
                line(&mut f, &obj(vec![("batch", Json::Int(b.id as i64)), ("end", Json::Str(e.clone()))]))?;
            }
        }
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

impl Writer {
    /// Step number `i` of the plan is done.
    pub fn done(&mut self, i: usize) -> io::Result<()> {
        line(&mut self.file, &obj(vec![("batch", Json::Int(self.id as i64)), ("done", Json::Int(i as i64))]))
    }

    /// A step added at the end of the plan (putting a temporary name right
    /// after a stop or a skipped step).
    pub fn add(&mut self, step: &Step) -> io::Result<()> {
        let pair = Json::Arr(vec![Json::Str(step.from.clone()), Json::Str(step.to.clone())]);
        line(&mut self.file, &obj(vec![("batch", Json::Int(self.id as i64)), ("add", pair)]))
    }

    /// The batch ended (see [`end`]).
    pub fn end(mut self, how: &str) -> io::Result<()> {
        line(&mut self.file, &obj(vec![("batch", Json::Int(self.id as i64)), ("end", Json::Str(how.to_owned()))]))?;
        self.file.sync_data()
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        WRITERS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Is `name` a temporary name a batch may have left?
pub fn is_temp(name: &str) -> bool {
    plan::is_temp(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xcmd-mr-log-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join(FILE_NAME)
    }

    #[test]
    fn writes_and_reads_back() {
        let path = temp_log("rw");
        let steps = vec![Step::new("a", ".a.xcmd-mr-1"), Step::new("b", "a"), Step::new(".a.xcmd-mr-1", "b"), Step::new("c\"\\\t", "d")];
        let mut w = begin(&path, "local", "C:\\x", &steps, None).unwrap();
        w.done(0).unwrap();
        w.done(1).unwrap();
        drop(w); // crashed
        let mut w = begin(&path, "local", "C:\\y", &steps[3..], Some(1)).unwrap();
        w.done(0).unwrap();
        w.add(&Step::new("d", "e")).unwrap();
        w.done(1).unwrap();
        w.end(end::DONE).unwrap();
        let b = read(&path);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].steps, steps);
        assert_eq!(b[0].done, vec![true, true, false, false]);
        assert!(b[0].interrupted());
        assert_eq!(b[1].end.as_deref(), Some("done"));
        assert_eq!((b[1].id, b[1].undo_of, b[1].path.as_str()), (2, Some(1), "C:\\y"));
        // Undo of the interrupted batch: b back to b, the temporary name to a.
        assert_eq!(b[0].undo_rows(), vec![(".a.xcmd-mr-1".to_owned(), "a".to_owned()), ("a".to_owned(), "b".to_owned())]);
        assert_eq!(b[1].steps.len(), 2);
        assert_eq!(b[1].undo_rows(), vec![("e".to_owned(), "c\"\\\t".to_owned())]);
        // Broken lines are skipped.
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"batch\":2,\"do\n").unwrap();
        assert_eq!(read(&path).len(), 2);
    }

    #[test]
    fn keeps_the_last_batches() {
        let path = temp_log("keep");
        for i in 0..KEEP + 3 {
            let w = begin(&path, "local", &format!("/{i}"), &[Step::new("a", "b")], None).unwrap();
            w.end(end::DONE).unwrap();
        }
        let b = read(&path);
        assert_eq!(b.len(), KEEP);
        assert_eq!(b.last().unwrap().path, format!("/{}", KEEP + 2));
        assert!(b.iter().all(|b| b.end.is_some()));
    }

    #[test]
    fn undo_rows_compose() {
        let b = LoggedBatch {
            id: 1,
            time: 0,
            plugin: "local".into(),
            path: "/".into(),
            steps: vec![Step::new("c", "d"), Step::new("b", "c"), Step::new("a", "b"), Step::new("x", "x2")],
            done: vec![true, true, true, false],
            end: Some(end::STOPPED.into()),
            undo_of: None,
        };
        assert_eq!(b.undo_rows(), vec![("d".into(), "c".into()), ("c".into(), "b".into()), ("b".into(), "a".into())]);
        assert_eq!(b.summary(), "3 items in /");
    }
}
