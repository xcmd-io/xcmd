//! Finding text or bytes in a viewed file, without reading all of it at once.
//!
//! What is looked for is a [`Pattern`]: a [`Needle`] (bytes, or text in
//! the file's encoding, where each character may have several forms: its
//! upper and lower case, when case doesn't matter), or a regular
//! expression ([`Regex`]). The file is read in
//! [`CHUNK`]-sized pieces, overlapping by the longest match, forwards or
//! backwards from where the search starts, wrapping around once at the end
//! (or the start). The pieces read are also handed back, so the viewer can
//! count their lines on the way: a search through the whole file makes its
//! line numbers exact.
//!
//! [`Searcher`] runs searches on a thread of its own; starting another
//! stops the one before. It also counts lines for "Go to" ([`find_line`]).

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use memchr::{memchr, memchr2, memchr3, memmem};
use regex::bytes::RegexBuilder;

use super::encoding::Encoding;
use super::source::ByteSource;
use crate::host::Waker;

/// How much is read at a time (a multiple of the viewer's blocks).
pub const CHUNK: u64 = 1024 * 1024;
/// How far a regular expression's match may run on past the piece it starts
/// in (longer matches across a boundary are not found).
pub const REGEX_OVERLAP: usize = 64 * 1024;
/// Bytes read before where a search starts, for `^`, `\b` and the like.
const CONTEXT: u64 = 16;

/// What to look for.
pub struct Needle {
    /// For each character, its forms as bytes (one form: exact bytes).
    units: Vec<Vec<Vec<u8>>>,
    /// When every character has one form: all of it, found with `memmem`.
    exact: Option<memmem::Finder<'static>>,
    /// The bytes a match can start with.
    first: Vec<u8>,
    /// The longest a match can be.
    max_len: usize,
    /// Matches start at multiples of this (2 in UTF-16).
    align: u64,
}

impl Needle {
    /// Text, in the file's encoding. `None` if it is empty, or if a
    /// character of it can't be written in that encoding.
    pub fn text(s: &str, encoding: Encoding, match_case: bool) -> Option<Needle> {
        let mut units = Vec::new();
        for c in s.chars() {
            let mut forms = vec![c];
            if !match_case {
                for other in [single(c.to_lowercase()), single(c.to_uppercase())].into_iter().flatten() {
                    if !forms.contains(&other) {
                        forms.push(other);
                    }
                }
            }
            let mut encoded: Vec<Vec<u8>> = Vec::new();
            for f in forms {
                if let Some(b) = encode(f, encoding) {
                    if !encoded.contains(&b) {
                        encoded.push(b);
                    }
                }
            }
            if encoded.is_empty() {
                return None;
            }
            units.push(encoded);
        }
        Self::new(units, encoding.unit() as u64)
    }

    /// These bytes, exactly.
    pub fn bytes(b: &[u8]) -> Option<Needle> {
        Self::new(b.iter().map(|&b| vec![vec![b]]).collect(), 1)
    }

    fn new(units: Vec<Vec<Vec<u8>>>, align: u64) -> Option<Needle> {
        if units.is_empty() {
            return None;
        }
        let exact = units.iter().all(|u| u.len() == 1).then(|| {
            let bytes: Vec<u8> = units.iter().flat_map(|u| u[0].iter().copied()).collect();
            memmem::Finder::new(&bytes).into_owned()
        });
        let mut first: Vec<u8> = units[0].iter().map(|f| f[0]).collect();
        first.sort_unstable();
        first.dedup();
        let max_len = units.iter().map(|u| u.iter().map(Vec::len).max().unwrap_or(0)).sum();
        Some(Needle { units, exact, first, max_len, align })
    }

    /// The longest a match can be, in bytes.
    pub fn max_len(&self) -> usize {
        self.max_len
    }

    /// The length of a match at `p` of `hay`.
    fn match_at(&self, hay: &[u8], p: usize) -> Option<usize> {
        let mut q = p;
        for forms in &self.units {
            let f = forms.iter().find(|f| hay[q..].starts_with(f))?;
            q += f.len();
        }
        Some(q - p)
    }

    /// Candidate starts of a match at or after `from` in `hay`.
    fn next_candidate(&self, hay: &[u8], from: usize) -> Option<usize> {
        let rest = &hay[from..];
        let i = match self.first[..] {
            [a] => memchr(a, rest),
            [a, b] => memchr2(a, b, rest),
            [a, b, c] => memchr3(a, b, c, rest),
            _ => rest.iter().position(|b| self.first.binary_search(b).is_ok()),
        }?;
        Some(from + i)
    }

    /// The first match starting at or after `from` in `hay` (which starts at
    /// offset `base` of the file): its start and length.
    pub fn find(&self, hay: &[u8], from: usize, base: u64) -> Option<(usize, usize)> {
        let aligned = |p: usize| (base + p as u64).is_multiple_of(self.align);
        let mut at = from;
        while at < hay.len() {
            let (p, n) = match &self.exact {
                Some(f) => {
                    let p = at + f.find(&hay[at..])?;
                    (p, Some(f.needle().len()))
                }
                None => {
                    let p = self.next_candidate(hay, at)?;
                    (p, self.match_at(hay, p))
                }
            };
            if let Some(n) = n.filter(|_| aligned(p)) {
                return Some((p, n));
            }
            at = p + 1;
        }
        None
    }

    /// The last match starting before `before` in `hay`.
    pub fn rfind(&self, hay: &[u8], before: usize, base: u64) -> Option<(usize, usize)> {
        let aligned = |p: usize| (base + p as u64).is_multiple_of(self.align);
        if let Some(f) = &self.exact {
            let n = f.needle().len();
            let mut end = (before + n).saturating_sub(1).min(hay.len());
            let finder = memmem::FinderRev::new(f.needle());
            while let Some(p) = finder.rfind(&hay[..end]) {
                if aligned(p) {
                    return Some((p, n));
                }
                end = p + n - 1;
            }
            return None;
        }
        let mut last = None;
        let mut at = 0;
        while let Some((p, n)) = self.find(hay, at, base) {
            if p >= before {
                break;
            }
            last = Some((p, n));
            at = p + 1;
        }
        last
    }
}

/// A regular expression, matched against the file's text.
///
/// In UTF-8 (and in Hex, as bytes) it is matched against the bytes as they
/// are. Other encodings are turned into UTF-8 first, a piece at a time,
/// with where each character came from, so that `é` or `\w` match there too.
pub struct Regex {
    re: regex::bytes::Regex,
    /// The file's encoding, if it has to be turned into UTF-8.
    decode: Option<Encoding>,
    align: u64,
}

impl Regex {
    /// `pattern` for text in `encoding` (`None`: bytes, in Hex, where `.` is
    /// any byte and `\xDE` a byte). `^` and `$` match at line starts and
    /// ends. Err: why it isn't a valid pattern.
    pub fn new(pattern: &str, encoding: Option<Encoding>, match_case: bool) -> Result<Regex, String> {
        let re = RegexBuilder::new(pattern)
            .case_insensitive(!match_case)
            .multi_line(true)
            .crlf(true)
            .unicode(encoding.is_some())
            .size_limit(16 * 1024 * 1024)
            .build()
            .map_err(|e| match e {
                regex::Error::Syntax(_) => "Not a valid pattern".to_owned(),
                regex::Error::CompiledTooBig(_) => "The pattern is too large".to_owned(),
                e => e.to_string(),
            })?;
        let decode = encoding.filter(|e| *e != Encoding::Utf8);
        Ok(Regex { re, decode, align: encoding.map_or(1, |e| e.unit() as u64) })
    }

    /// The non-empty matches in `hay` starting at or after `from`.
    fn matches(&self, hay: &[u8], from: usize) -> Vec<(usize, usize)> {
        let collect = |text: &[u8], from: usize| {
            let mut out = Vec::new();
            let mut at = from;
            while at <= text.len() {
                let Some(m) = self.re.find_at(text, at) else { break };
                if m.end() > m.start() {
                    out.push((m.start(), m.end()));
                    at = m.end();
                } else {
                    at = m.end() + 1;
                }
            }
            out
        };
        let Some(encoding) = self.decode else { return collect(hay, from) };
        // To UTF-8, with where each byte of it came from.
        let mut text = Vec::with_capacity(hay.len() + hay.len() / 2);
        let mut origin: Vec<u32> = Vec::with_capacity(text.capacity());
        encoding.for_each_char(hay, |c, at| {
            let mut buf = [0; 4];
            for &b in c.encode_utf8(&mut buf).as_bytes() {
                text.push(b);
                origin.push(at as u32);
            }
        });
        origin.push(hay.len() as u32);
        let start = origin.partition_point(|&o| (o as usize) < from);
        collect(&text, start).into_iter().map(|(s, e)| (origin[s] as usize, origin[e] as usize)).collect()
    }
}

/// What a search looks for.
#[allow(clippy::large_enum_variant)] // one per search
pub enum Pattern {
    Plain(Needle),
    Regex(Regex),
}

impl Pattern {
    /// How far a match may run past the piece it starts in.
    fn overlap(&self) -> usize {
        match self {
            Pattern::Plain(n) => n.max_len().saturating_sub(1),
            Pattern::Regex(_) => REGEX_OVERLAP,
        }
    }

    fn align(&self) -> u64 {
        match self {
            Pattern::Plain(n) => n.align,
            Pattern::Regex(r) => r.align,
        }
    }

    /// The first match starting at or after `from` in `hay` (at offset
    /// `base` of the file): its start and length.
    pub fn find(&self, hay: &[u8], from: usize, base: u64) -> Option<(usize, usize)> {
        match self {
            Pattern::Plain(n) => n.find(hay, from, base),
            Pattern::Regex(r) => r.matches(hay, from).first().map(|&(s, e)| (s, e - s)),
        }
    }

    /// The last match starting before `before`, at or after `from`.
    fn rfind(&self, hay: &[u8], from: usize, before: usize, base: u64) -> Option<(usize, usize)> {
        match self {
            Pattern::Plain(n) => n.rfind(hay, before, base).filter(|(p, _)| *p >= from),
            Pattern::Regex(r) => r.matches(hay, from).into_iter().rfind(|&(s, _)| s < before).map(|(s, e)| (s, e - s)),
        }
    }

    /// All the matches in `hay` (at offset `base`), as file offsets.
    pub fn find_all(&self, hay: &[u8], base: u64) -> Vec<(u64, u64)> {
        let pairs: Vec<(usize, usize)> = match self {
            Pattern::Plain(n) => {
                let mut out = Vec::new();
                let mut at = 0;
                while let Some((p, len)) = n.find(hay, at, base) {
                    out.push((p, p + len));
                    at = p + len.max(1);
                }
                out
            }
            Pattern::Regex(r) => r.matches(hay, 0),
        };
        pairs.into_iter().map(|(s, e)| (base + s as u64, base + e as u64)).collect()
    }
}

/// `text`, as a regular expression that matches it literally.
pub fn escape(text: &str) -> String {
    regex::escape(text)
}

/// The character, if `chars` is exactly one.
fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
    let c = chars.next()?;
    chars.next().is_none().then_some(c)
}

/// A character's bytes in an encoding.
fn encode(c: char, encoding: Encoding) -> Option<Vec<u8>> {
    match encoding {
        Encoding::Utf8 => Some(c.encode_utf8(&mut [0; 4]).as_bytes().to_vec()),
        Encoding::Utf16Le => Some(c.encode_utf16(&mut [0; 2]).iter().flat_map(|u| u.to_le_bytes()).collect()),
        Encoding::Utf16Be => Some(c.encode_utf16(&mut [0; 2]).iter().flat_map(|u| u.to_be_bytes()).collect()),
        e => e.byte_of(c).map(|b| vec![b]),
    }
}

/// Bytes typed as hex digits: "41 42 ff", "4142FF", "0x41 0x42". `None` if
/// it isn't that.
pub fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.replace("0x", " ").replace("0X", " ");
    let digits: Vec<u8> = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    if digits.is_empty() || !digits.len().is_multiple_of(2) {
        return None;
    }
    Some(digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Forward,
    Backward,
}

/// A match.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    pub start: u64,
    pub end: u64,
    /// It was found after going round the end (or the start) of the file.
    pub wrapped: bool,
}

/// Searches `src` from `from`: forwards, the first match starting at or
/// after it; backwards, the last starting before it. If there is none, it
/// goes on from the other end, up to `from`. `step(searched, start, chunk)`
/// is called for every piece read (`searched`: bytes so far); when it
/// returns false the search stops (an `Interrupted` error).
pub fn search(
    src: &mut dyn ByteSource,
    pattern: &Pattern,
    from: u64,
    dir: Direction,
    mut step: impl FnMut(u64, u64, &[u8]) -> bool,
) -> io::Result<Option<Found>> {
    let len = src.len();
    let from = from.min(len);
    let overlap = pattern.overlap() as u64;
    let align = pattern.align();
    let mut searched = 0;
    let mut buf = Vec::new();
    // Reads `a..b` with a little before it (for `^`, `\b`), from a whole
    // code unit; returns where in `buf` offset `a` is.
    let read = |src: &mut dyn ByteSource, a: u64, b: u64, buf: &mut Vec<u8>| -> io::Result<(u64, usize)> {
        let start = a.saturating_sub(CONTEXT) / align * align;
        buf.resize((b - start) as usize, 0);
        let n = src.read_at(start, buf)?;
        buf.truncate(n);
        Ok((start, ((a - start) as usize).min(buf.len())))
    };
    let stopped = || io::Error::new(io::ErrorKind::Interrupted, "Search stopped");
    match dir {
        Direction::Forward => {
            // Match starts in `lo..hi`.
            for (lo, hi, wrapped) in [(from, len, false), (0, from, true)] {
                let mut pos = lo;
                while pos < hi {
                    let stop = ((pos / CHUNK + 1) * CHUNK).min(hi);
                    let (base, at) = read(src, pos, (stop + overlap).min(len), &mut buf)?;
                    if let Some((p, n)) = pattern.find(&buf, at, base) {
                        if base + (p as u64) < stop {
                            let start = base + p as u64;
                            return Ok(Some(Found { start, end: start + n as u64, wrapped }));
                        }
                    }
                    searched += stop - pos;
                    let piece = &buf[at..(at + (stop - pos) as usize).min(buf.len())];
                    if !step(searched, pos, piece) {
                        return Err(stopped());
                    }
                    pos = stop;
                }
            }
        }
        Direction::Backward => {
            for (lo, hi, wrapped) in [(0, from, false), (from, len, true)] {
                let mut end = hi;
                while end > lo {
                    let start = ((end - 1) / CHUNK * CHUNK).max(lo);
                    let (base, at) = read(src, start, (end + overlap).min(len), &mut buf)?;
                    if let Some((p, n)) = pattern.rfind(&buf, at, (end - base) as usize, base) {
                        let s = base + p as u64;
                        return Ok(Some(Found { start: s, end: s + n as u64, wrapped }));
                    }
                    searched += end - start;
                    let piece = &buf[at..(at + (end - start) as usize).min(buf.len())];
                    if !step(searched, start, piece) {
                        return Err(stopped());
                    }
                    end = start;
                }
            }
        }
    }
    Ok(None)
}

/// Where line `target` starts, counting from `from`, which is in line
/// `line` (and before `target`'s start): the offset after its line's
/// `target - line`-th newline. If the file ends first: an offset in its
/// last line (counted from `from`), and that line's number.
pub fn find_line(
    src: &mut dyn ByteSource,
    encoding: Encoding,
    from: u64,
    line: u64,
    target: u64,
    mut step: impl FnMut(u64, u64, &[u8]) -> bool,
) -> io::Result<(u64, u64)> {
    if target <= line {
        return Ok((from, line));
    }
    let len = src.len();
    let mut need = target - line;
    let mut pos = from;
    // The ends of the last two newlines seen (the starts of the lines after them).
    let (mut before_last, mut last): (Option<u64>, Option<u64>) = (None, None);
    let mut searched = 0;
    let mut buf = Vec::new();
    while pos < len {
        let stop = ((pos / CHUNK + 1) * CHUNK).min(len);
        buf.resize((stop - pos) as usize, 0);
        let n = src.read_at(pos, &mut buf)?;
        buf.truncate(n);
        let count = u64::from(encoding.count_newlines(&buf));
        if count >= need {
            let mut at = 0;
            for _ in 0..need {
                before_last = last;
                at = encoding.next_newline_end(&buf, at).expect("counted");
                last = Some(pos + at as u64);
            }
            if pos + (at as u64) < len {
                return Ok((pos + at as u64, target));
            }
            need = 0; // that newline ends the file: on to the end below
        } else {
            // The last two newlines of this piece.
            if let Some(e1) = encoding.prev_newline_end(&buf, buf.len()) {
                let e0 = encoding.prev_newline_end(&buf, e1 - encoding.unit());
                before_last = e0.map(|e0| pos + e0 as u64).or(last);
                last = Some(pos + e1 as u64);
            }
            need -= count;
        }
        searched += stop - pos;
        if !step(searched, pos, &buf) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped"));
        }
        if n == 0 || need == 0 {
            break;
        }
        pos = stop;
    }
    // The end of the file: its last line (a newline at the very end starts none).
    let reached = target - need;
    Ok(match last {
        Some(l) if l >= len => (before_last.unwrap_or(from), reached - 1),
        Some(l) => (l, reached),
        None => (from, reached),
    })
}

/// What a job on the search thread does.
pub enum Task {
    /// Searches from an offset.
    Find(Arc<Pattern>, u64, Direction),
    /// Counts to a line (see [`find_line`]): from this offset, which is in
    /// this line, to that line.
    Line { encoding: Encoding, from: u64, line: u64, target: u64 },
}

/// How a job ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Found(Option<Found>),
    /// The offset of the line, and its number (less than asked for if the
    /// file has fewer lines).
    Line(u64, u64),
}

/// Opens the file to search (on the search thread).
pub type Open = Box<dyn FnOnce() -> io::Result<Box<dyn ByteSource>> + Send>;
/// Gets every piece read: its offset and bytes.
pub type OnChunk = Box<dyn FnMut(u64, &[u8]) + Send>;

struct Job {
    open: Open,
    task: Task,
    on_chunk: OnChunk,
    searched: Arc<AtomicU64>,
    reply: mpsc::Sender<io::Result<Outcome>>,
    generation: u64,
}

#[derive(Default)]
struct Shared {
    job: Mutex<(Option<Job>, bool)>, // (waiting, quit)
    cv: Condvar,
    generation: AtomicU64,
}

/// A search going on.
pub struct Running {
    pub rx: Receiver<io::Result<Outcome>>,
    /// Bytes searched so far.
    pub searched: Arc<AtomicU64>,
}

/// The viewer's search thread.
pub struct Searcher {
    shared: Arc<Shared>,
}

impl Searcher {
    pub fn new(waker: Waker) -> Self {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        thread::Builder::new()
            .name("xcmd-search".into())
            .spawn(move || loop {
                let job = {
                    let mut guard = s.job.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if guard.1 {
                            return;
                        }
                        if let Some(job) = guard.0.take() {
                            break job;
                        }
                        guard = s.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Job { open, task, mut on_chunk, searched, reply, generation } = job;
                let current = || s.generation.load(Ordering::Acquire) == generation;
                let mut woken = Instant::now();
                let mut step = |n: u64, at: u64, chunk: &[u8]| {
                    searched.store(n, Ordering::Relaxed);
                    on_chunk(at, chunk);
                    // Progress, a few times a second.
                    if woken.elapsed() > Duration::from_millis(100) {
                        woken = Instant::now();
                        waker();
                    }
                    current()
                };
                let result = open().and_then(|mut src| match task {
                    Task::Find(pattern, from, dir) => search(src.as_mut(), &pattern, from, dir, &mut step).map(Outcome::Found),
                    Task::Line { encoding, from, line, target } => {
                        find_line(src.as_mut(), encoding, from, line, target, &mut step).map(|(at, l)| Outcome::Line(at, l))
                    }
                });
                if current() && reply.send(result).is_ok() {
                    waker();
                }
            })
            .expect("search thread");
        Searcher { shared }
    }

    /// Starts a search, stopping the one before.
    pub fn start(&self, open: Open, pattern: Arc<Pattern>, from: u64, dir: Direction, on_chunk: OnChunk) -> Running {
        self.run(open, Task::Find(pattern, from, dir), on_chunk)
    }

    /// Starts a job, stopping the one before.
    pub fn run(&self, open: Open, task: Task, on_chunk: OnChunk) -> Running {
        let (reply, rx) = mpsc::channel();
        let searched = Arc::new(AtomicU64::new(0));
        let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let job = Job { open, task, on_chunk, searched: searched.clone(), reply, generation };
        self.shared.job.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(job);
        self.shared.cv.notify_one();
        Running { rx, searched }
    }

    /// Stops the search going on, if any.
    pub fn stop(&self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.shared.job.lock().unwrap_or_else(|e| e.into_inner()).0 = None;
    }
}

impl Drop for Searcher {
    fn drop(&mut self) {
        self.stop();
        self.shared.job.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.shared.cv.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::super::source::MemSource;
    use super::*;

    fn all(n: &Needle, hay: &[u8]) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some((p, _)) = n.find(hay, at, 0) {
            out.push(p);
            at = p + 1;
        }
        out
    }

    #[test]
    fn finds_text_in_each_encoding() {
        let n = Needle::text("Straße", Encoding::Utf8, false).unwrap();
        let hay = "x STRAßE y straße z Strasse".as_bytes();
        assert_eq!(all(&n, hay), [2, 12]);
        let n = Needle::text("straße", Encoding::Utf8, true).unwrap();
        assert_eq!(all(&n, hay), [12], "with Match case only the exact one");
        assert!(n.exact.is_some(), "an exact search uses memmem");

        let le: Vec<u8> = "abc ÁBC abc".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let n = Needle::text("ábc", Encoding::Utf16Le, false).unwrap();
        assert_eq!(all(&n, &le), [8]);
        // Not at an odd offset: the bytes "b\0c" there are no match.
        let n = Needle::text("\u{6200}", Encoding::Utf16Le, true).unwrap(); // bytes 00 62
        assert_eq!(all(&n, &le), Vec::<usize>::new());

        let w = b"caf\xe9 \x80 CAF\xc9";
        let n = Needle::text("Café", Encoding::Windows1252, false).unwrap();
        assert_eq!(all(&n, w), [0, 7]);
        assert_eq!(all(&Needle::text("€", Encoding::Windows1252, true).unwrap(), w), [5]);
        assert!(Needle::text("日本", Encoding::Windows1252, false).is_none(), "can't be in this file");
        assert!(Needle::text("", Encoding::Utf8, false).is_none());
    }

    #[test]
    fn finds_backwards() {
        let n = Needle::text("ab", Encoding::Utf8, false).unwrap();
        let hay = b"ab..AB..ab";
        assert_eq!(n.rfind(hay, hay.len(), 0), Some((8, 2)));
        assert_eq!(n.rfind(hay, 8, 0), Some((4, 2)));
        assert_eq!(n.rfind(hay, 4, 0), Some((0, 2)));
        assert_eq!(n.rfind(hay, 0, 0), None);
        let n = Needle::bytes(b"..").unwrap();
        assert_eq!(n.rfind(hay, 7, 0), Some((6, 2)), "a match may run past `before`");
        assert_eq!(n.rfind(hay, 6, 0), Some((2, 2)));
    }

    #[test]
    fn reads_hex() {
        assert_eq!(parse_hex("41 42 ff"), Some(vec![0x41, 0x42, 0xFF]));
        assert_eq!(parse_hex("4142FF"), Some(vec![0x41, 0x42, 0xFF]));
        assert_eq!(parse_hex("0x41, 0x42"), Some(vec![0x41, 0x42]));
        assert_eq!(parse_hex("414"), None);
        assert_eq!(parse_hex("hello"), None);
        assert_eq!(parse_hex(""), None);
    }

    /// A file of `n` bytes with `needle` at these offsets.
    fn file(n: usize, at: &[usize], needle: &[u8]) -> Vec<u8> {
        let mut d: Vec<u8> = (0..n).map(|i| b"abcdefghij"[i % 10]).collect();
        for &a in at {
            d[a..a + needle.len()].copy_from_slice(needle);
        }
        d
    }

    #[test]
    fn searches_a_file_in_pieces_and_wraps() {
        let c = CHUNK as usize;
        // Matches across piece boundaries too.
        let at = [100, c - 3, 2 * c + 500, 3 * c - 1];
        let data = file(3 * c + 1000, &at, b"NEEDLE");
        let n = Pattern::Plain(Needle::text("needle", Encoding::Utf8, false).unwrap());
        let mut src = MemSource(data.clone());
        let mut pieces = 0;
        let mut go = |from, dir| search(&mut src, &n, from, dir, |_, _, _| true).unwrap().map(|f| (f.start, f.wrapped));
        assert_eq!(go(0, Direction::Forward), Some((100, false)));
        assert_eq!(go(101, Direction::Forward), Some(((c - 3) as u64, false)));
        assert_eq!(go(c as u64 - 2, Direction::Forward), Some(((2 * c + 500) as u64, false)));
        assert_eq!(go(2 * c as u64 + 501, Direction::Forward), Some(((3 * c - 1) as u64, false)));
        assert_eq!(go(3 * c as u64, Direction::Forward), Some((100, true)), "round the end");
        assert_eq!(go(3 * c as u64, Direction::Backward), Some(((3 * c - 1) as u64, false)));
        assert_eq!(go(3 * c as u64 - 1, Direction::Backward), Some(((2 * c + 500) as u64, false)));
        assert_eq!(go(c as u64 - 3, Direction::Backward), Some((100, false)));
        assert_eq!(go(100, Direction::Backward), Some(((3 * c - 1) as u64, true)), "round the start");
        // Every byte is seen once when nothing is found.
        let n = Pattern::Plain(Needle::text("nothere", Encoding::Utf8, false).unwrap());
        let mut seen = 0;
        let r = search(&mut src, &n, 12345, Direction::Forward, |s, _, chunk| {
            pieces += 1;
            seen += chunk.len() as u64;
            assert_eq!(s, seen);
            true
        });
        assert_eq!(r.unwrap(), None);
        assert_eq!(seen, data.len() as u64);
        assert!(pieces >= 4);
        // Stopped.
        let r = search(&mut src, &n, 0, Direction::Backward, |_, _, _| false);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn pieces_start_at_chunk_boundaries() {
        let data = file(3 * CHUNK as usize, &[], b"");
        let n = Pattern::Plain(Needle::bytes(b"zz").unwrap());
        let mut starts = Vec::new();
        search(&mut MemSource(data), &n, 1000, Direction::Forward, |_, at, chunk| {
            starts.push((at, chunk.len() as u64));
            true
        })
        .unwrap();
        assert_eq!(starts[0], (1000, CHUNK - 1000));
        assert_eq!(starts[1], (CHUNK, CHUNK), "then whole aligned chunks");
        assert_eq!(*starts.last().unwrap(), (0, 1000), "and round to where it started");
    }

    fn re(p: &str, e: Option<Encoding>, case: bool) -> Pattern {
        Pattern::Regex(Regex::new(p, e, case).unwrap())
    }

    #[test]
    fn regular_expressions() {
        let utf8 = Some(Encoding::Utf8);
        let hay = "first line\r\nError 42: café\nerror 7\n".as_bytes();
        let all = |p: &Pattern, hay: &[u8]| p.find_all(hay, 0).into_iter().map(|(s, e)| (s as usize, e as usize)).collect::<Vec<_>>();
        let p = re(r"error \d+", utf8, false);
        assert_eq!(all(&p, hay), [(12, 20), (28, 35)]);
        assert_eq!(all(&re(r"error \d+", utf8, true), hay), [(28, 35)], "Match case");
        // ^ and $ at lines (also before \r\n); Unicode classes.
        assert_eq!(all(&re(r"^\w+$", utf8, false), b"one\r\ntwo words\nthree"), [(0, 3), (15, 20)]);
        assert_eq!(all(&re(r"caf\w", utf8, false), hay), [(22, 27)], "é is a word character");
        // Empty matches are skipped.
        assert_eq!(all(&re(r"x*", utf8, false), b"abxxc"), [(2, 4)]);
        // `^` knows what is before where the search starts.
        let p = re(r"^line", utf8, false);
        assert_eq!(p.find(b"a line\nline", 2, 0), Some((7, 4)), "not at 2, which is mid-line");
        // Bytes, in Hex: `.` is any byte.
        let p = re(r"\xDE.\xBE", None, true);
        assert_eq!(p.find(&[0, 0xDE, 0xFF, 0xBE, 1], 0, 0), Some((1, 3)));
        // UTF-16 and Windows-1252: matched as text, offsets in the file.
        let le: Vec<u8> = "x Straße ÉCOLE".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let p = re(r"stra\w+e", Some(Encoding::Utf16Le), false);
        assert_eq!(p.find(&le, 0, 0), Some((4, 12)));
        assert_eq!(re(r"école", Some(Encoding::Utf16Le), false).find(&le, 0, 0), Some((18, 10)));
        let w = b"caf\xe9 \x80 5";
        assert_eq!(re(r"é \S \d", Some(Encoding::Windows1252), true).find(w, 0, 0), Some((3, 5)));
        // Not valid.
        assert_eq!(Regex::new(r"a(b", utf8, false).err().as_deref(), Some("Not a valid pattern"));
        assert_eq!(escape("a.b*"), r"a\.b\*");
    }

    #[test]
    fn regular_expressions_through_a_file() {
        let c = CHUNK as usize;
        let mut d = file(3 * c, &[], b"");
        d[c - 2..c + 3].copy_from_slice(b"\nid=7"); // across a piece boundary
        d[2 * c + 10..2 * c + 16].copy_from_slice(b"\nid=42");
        let p = re(r"^id=\d+", Some(Encoding::Utf8), true);
        let mut src = MemSource(d);
        let mut go = |from, dir| search(&mut src, &p, from, dir, |_, _, _| true).unwrap().map(|f| (f.start, f.end, f.wrapped));
        let (a, b) = ((c - 1) as u64, (2 * c + 11) as u64);
        assert_eq!(go(0, Direction::Forward), Some((a, a + 4, false)));
        assert_eq!(go(a + 1, Direction::Forward), Some((b, b + 5, false)));
        assert_eq!(go(b + 1, Direction::Forward), Some((a, a + 4, true)));
        assert_eq!(go(b, Direction::Backward), Some((a, a + 4, false)));
        assert_eq!(go(a, Direction::Backward), Some((b, b + 5, true)));
        // From just after a match, back to it.
        assert_eq!(go(a + 1, Direction::Backward), Some((a, a + 4, false)));
    }

    #[test]
    fn counts_to_a_line() {
        let c = CHUNK as usize;
        // Lines of 100 bytes; line n starts at (n - 1) * 100.
        let data = format!("{}\n", "x".repeat(99)).repeat(3 * c / 100).into_bytes();
        let lines = data.len() as u64 / 100;
        let mut src = MemSource(data.clone());
        let mut go = |from, line, target| find_line(&mut src, Encoding::Utf8, from, line, target, |_, _, _| true).unwrap();
        assert_eq!(go(0, 1, 1), (0, 1));
        assert_eq!(go(0, 1, 2), (100, 2));
        assert_eq!(go(0, 1, 20_000), (1_999_900, 20_000), "across pieces");
        // From further on (a block start, mid-line), knowing its line.
        let from = 3 * 65536u64;
        let line = 1 + from / 100;
        assert_eq!(go(from, line, 20_000), (1_999_900, 20_000));
        // Past the end: the last line.
        assert_eq!(go(0, 1, lines + 50), ((lines - 1) * 100, lines));
        assert_eq!(go(0, 1, lines + 1), ((lines - 1) * 100, lines), "a newline at the end starts no line");
        // UTF-16.
        let le: Vec<u8> = "a\nbb\nccc".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut src = MemSource(le);
        assert_eq!(find_line(&mut src, Encoding::Utf16Le, 0, 1, 3, |_, _, _| true).unwrap(), (10, 3));
        assert_eq!(find_line(&mut src, Encoding::Utf16Le, 0, 1, 9, |_, _, _| true).unwrap(), (10, 3));
    }

    #[test]
    fn the_thread_finds_and_the_newest_wins() {
        let data = Arc::new(file(5 * CHUNK as usize, &[CHUNK as usize], b"MARK"));
        let s = Searcher::new(Arc::new(|| {}));
        let open = |d: &Arc<Vec<u8>>| -> Open {
            let d = d.clone();
            Box::new(move || Ok(Box::new(MemSource((*d).clone())) as Box<dyn ByteSource>))
        };
        let needle = Arc::new(Pattern::Plain(Needle::text("mark", Encoding::Utf8, false).unwrap()));
        let counted = Arc::new(AtomicU64::new(0));
        let c = counted.clone();
        // The first one is slow: it is still going when the second starts.
        struct Slow(MemSource);
        impl ByteSource for Slow {
            fn len(&self) -> u64 {
                self.0.len()
            }
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(50));
                self.0.read_at(offset, buf)
            }
        }
        let d = data.clone();
        let slow: Open = Box::new(move || Ok(Box::new(Slow(MemSource((*d).clone()))) as Box<dyn ByteSource>));
        let first = s.start(slow, needle.clone(), 2 * CHUNK, Direction::Forward, Box::new(|_, _| {}));
        thread::sleep(Duration::from_millis(20));
        let second = s.start(
            open(&data),
            needle,
            0,
            Direction::Backward,
            Box::new(move |_, chunk| {
                c.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }),
        );
        let Outcome::Found(Some(found)) = second.rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap() else { panic!("not found") };
        assert_eq!((found.start, found.end, found.wrapped), (CHUNK, CHUNK + 4, true));
        assert_eq!(counted.load(Ordering::Relaxed), 3 * CHUNK, "the pieces searched (4, 3, 2) were handed on");
        assert!(first.rx.recv_timeout(Duration::from_millis(200)).is_err(), "the first one was dropped");
    }
}
