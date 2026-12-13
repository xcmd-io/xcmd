//! The console's input: keys from the terminal's bytes, and a multi-line
//! editor drawn after the prompt, with history.
//!
//! The console turns on bracketed paste (a paste is inserted whole, never
//! run line by line) and xterm's modifyOtherKeys mode 1, so that Ctrl+Enter
//! and Shift+Enter arrive apart from Enter.

use unicode_width::UnicodeWidthChar;

/// Bytes that turn on (and off) what the console needs of the terminal.
pub const MODES_ON: &str = "\x1b[?2004h\x1b[>4;1m";
pub const MODES_OFF: &str = "\x1b[?2004l\x1b[>4;0m";

/// How many columns a tab takes.
const TAB: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    /// Ctrl+Enter: runs whatever was typed. (xcmd keeps it for inserting
    /// names, but sends it after a command from its command line.)
    CtrlEnter,
    /// F5, as in SSMS: runs whatever was typed.
    F5,
    /// Shift+Enter: a new line, never runs.
    ShiftEnter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    /// Ctrl and a letter (lower case): Ctrl+C is `Ctrl('c')`.
    Ctrl(char),
    Tab,
    Esc,
    Paste(String),
}

/// Turns the terminal's bytes into keys; keeps what isn't whole yet.
#[derive(Default)]
pub struct Keys {
    pending: Vec<u8>,
    /// Inside a bracketed paste: what was pasted so far.
    paste: Option<Vec<u8>>,
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl Keys {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut keys = Vec::new();
        let mut i = 0;
        let buf = std::mem::take(&mut self.pending);
        while i < buf.len() {
            if let Some(paste) = &mut self.paste {
                match find(&buf[i..], PASTE_END) {
                    Some(at) => {
                        paste.extend_from_slice(&buf[i..i + at]);
                        let text = String::from_utf8_lossy(paste).into_owned();
                        keys.push(Key::Paste(text));
                        self.paste = None;
                        i += at + PASTE_END.len();
                    }
                    None => {
                        // Keep what could be the start of the end marker.
                        let keep = (1..PASTE_END.len()).rev().find(|&n| buf[i..].ends_with(&PASTE_END[..n])).unwrap_or(0);
                        paste.extend_from_slice(&buf[i..buf.len() - keep]);
                        self.pending = buf[buf.len() - keep..].to_vec();
                        return keys;
                    }
                }
                continue;
            }
            match parse(&buf[i..]) {
                Parsed::Key(key, n) => {
                    if let Some(key) = key {
                        keys.push(key);
                    }
                    i += n;
                }
                Parsed::PasteStart(n) => {
                    self.paste = Some(Vec::new());
                    i += n;
                }
                Parsed::Incomplete => {
                    self.pending = buf[i..].to_vec();
                    return keys;
                }
            }
        }
        keys
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

enum Parsed {
    /// A key (or something ignored) and the bytes it took.
    Key(Option<Key>, usize),
    PasteStart(usize),
    Incomplete,
}

fn parse(b: &[u8]) -> Parsed {
    let key = |k: Key, n: usize| Parsed::Key(Some(k), n);
    match b[0] {
        b'\r' => key(Key::Enter, if b.get(1) == Some(&b'\n') { 2 } else { 1 }),
        b'\n' => key(Key::Enter, 1),
        b'\t' => key(Key::Tab, 1),
        0x7f | 0x08 => key(Key::Backspace, 1),
        0x1b => escape(b),
        c @ 0x01..=0x1a => key(Key::Ctrl((b'a' + c - 1) as char), 1),
        c if c < 0x20 => Parsed::Key(None, 1),
        _ => {
            // One UTF-8 character.
            let len = match b[0] {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            if b.len() < len {
                return Parsed::Incomplete;
            }
            match std::str::from_utf8(&b[..len]).ok().and_then(|s| s.chars().next()) {
                Some(c) => key(Key::Char(c), len),
                None => Parsed::Key(None, 1),
            }
        }
    }
}

/// An escape sequence: CSI (`ESC [`), SS3 (`ESC O`), Alt+key, or Esc.
fn escape(b: &[u8]) -> Parsed {
    let key = |k: Key, n: usize| Parsed::Key(Some(k), n);
    match b.get(1) {
        // Esc alone: a whole input of one byte.
        None => key(Key::Esc, 1),
        Some(b'[') => {
            let mut end = 2;
            while end < b.len() && (0x20..0x40).contains(&b[end]) {
                end += 1;
            }
            let Some(&last) = b.get(end) else { return Parsed::Incomplete };
            let params = std::str::from_utf8(&b[2..end]).unwrap_or_default();
            let n = end + 1;
            let nums: Vec<u32> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
            let mods = nums.get(1).copied().unwrap_or(1).saturating_sub(1);
            let ctrl = mods & 4 != 0;
            match last {
                b'A' => key(Key::Up, n),
                b'B' => key(Key::Down, n),
                b'C' => key(if ctrl || mods & 2 != 0 { Key::WordRight } else { Key::Right }, n),
                b'D' => key(if ctrl || mods & 2 != 0 { Key::WordLeft } else { Key::Left }, n),
                b'H' => key(Key::Home, n),
                b'F' => key(Key::End, n),
                b'~' => match nums[0] {
                    1 | 7 => key(Key::Home, n),
                    4 | 8 => key(Key::End, n),
                    3 => key(Key::Delete, n),
                    15 => key(Key::F5, n),
                    200 => Parsed::PasteStart(n),
                    // modifyOtherKeys: ESC [ 27 ; mods ; code ~
                    27 => other(nums.get(2).copied().unwrap_or(0), nums.get(1).copied().unwrap_or(1).saturating_sub(1), n),
                    _ => Parsed::Key(None, n),
                },
                // CSI u: ESC [ code ; mods u
                b'u' => other(nums[0], mods, n),
                _ => Parsed::Key(None, n),
            }
        }
        Some(b'O') => match b.get(2) {
            None => Parsed::Incomplete,
            Some(b'A') => key(Key::Up, 3),
            Some(b'B') => key(Key::Down, 3),
            Some(b'C') => key(Key::Right, 3),
            Some(b'D') => key(Key::Left, 3),
            Some(b'H') => key(Key::Home, 3),
            Some(b'F') => key(Key::End, 3),
            Some(_) => Parsed::Key(None, 3),
        },
        Some(b'b') => key(Key::WordLeft, 2),
        Some(b'f') => key(Key::WordRight, 2),
        Some(b'\r') => key(Key::ShiftEnter, 2),
        Some(_) => Parsed::Key(None, 2),
    }
}

/// A key with modifiers (`mods`: 1 Shift, 2 Alt, 4 Ctrl) as
/// modifyOtherKeys or CSI u send it.
fn other(code: u32, mods: u32, n: usize) -> Parsed {
    let ctrl = mods & 4 != 0;
    let key = match code {
        13 if ctrl => Key::CtrlEnter,
        13 if mods & 1 != 0 => Key::ShiftEnter,
        13 => Key::Enter,
        9 => Key::Tab,
        127 | 8 => Key::Backspace,
        27 => Key::Esc,
        c => match char::from_u32(c) {
            Some(c) if ctrl && c.is_ascii_alphabetic() => Key::Ctrl(c.to_ascii_lowercase()),
            Some(c) if !ctrl && !c.is_control() => Key::Char(c),
            _ => return Parsed::Key(None, n),
        },
    };
    Parsed::Key(Some(key), n)
}

/// What a key asks of the console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    /// The input changed or the cursor moved: draw it again.
    Changed,
    /// Nothing happened.
    None,
    /// Enter at the end of the last line (`force`: Ctrl+Enter): run it,
    /// if it is finished.
    Submit { force: bool },
    /// Ctrl+C.
    Interrupt,
    /// Ctrl+D on empty input.
    Exit,
    /// Ctrl+L.
    ClearScreen,
}

/// The input: lines, the cursor (line, character), history, and where it
/// was drawn.
pub struct Editor {
    lines: Vec<Vec<char>>,
    row: usize,
    col: usize,
    history: Vec<String>,
    /// The history entry shown (browsing with ↑/↓), and the input from
    /// before browsing.
    browsing: Option<usize>,
    draft: Option<String>,
    /// The terminal's width.
    pub width: usize,
    /// Rows of the terminal from the input's first to the cursor's.
    cursor_row: usize,
}

/// The width of `c` on the terminal (a tab: `TAB`).
fn char_width(c: char) -> usize {
    if c == '\t' { TAB } else { c.width().unwrap_or(0) }
}

fn chars_width(chars: &[char]) -> usize {
    chars.iter().map(|&c| char_width(c)).sum()
}

/// A prompt: as shown (with colors) and its width.
#[derive(Clone, Debug, Default)]
pub struct Prompt {
    pub first: String,
    /// For the lines after the first: as wide as the first.
    pub more: String,
    pub width: usize,
}

impl Editor {
    pub fn new(history: Vec<String>, width: usize) -> Self {
        Self { lines: vec![Vec::new()], row: 0, col: 0, history, browsing: None, draft: None, width: width.max(10), cursor_row: 0 }
    }

    pub fn text(&self) -> String {
        self.lines.iter().map(|l| l.iter().collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// A new, empty input at a new prompt (nothing drawn yet).
    pub fn clear(&mut self) {
        self.set_text("");
        self.browsing = None;
        self.draft = None;
        self.cursor_row = 0;
    }

    /// Nothing of the input is on the terminal any more (it was cleared,
    /// or written over): the next draw starts where the cursor is.
    pub fn clear_drawn(&mut self) {
        self.cursor_row = 0;
    }

    /// Replaces the input; the cursor goes to its end.
    pub fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(|l| l.chars().collect()).collect();
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
    }

    /// Adds `entry` to the history (not twice in a row); the history.
    pub fn remember(&mut self, entry: &str) -> &[String] {
        if !entry.trim().is_empty() && self.history.last().map(String::as_str) != Some(entry) {
            self.history.push(entry.to_owned());
        }
        &self.history
    }

    fn edited(&mut self) -> Edit {
        self.browsing = None;
        Edit::Changed
    }

    pub fn insert(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\r' => {}
                '\n' => self.newline(),
                c if c == '\t' || !c.is_control() => {
                    self.lines[self.row].insert(self.col, c);
                    self.col += 1;
                }
                _ => {}
            }
        }
    }

    fn newline(&mut self) {
        let rest = self.lines[self.row].split_off(self.col);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.col = 0;
    }

    fn word_left(&mut self) {
        if self.col == 0 {
            if self.row > 0 {
                self.row -= 1;
                self.col = self.lines[self.row].len();
            }
            return;
        }
        let line = &self.lines[self.row];
        while self.col > 0 && !line[self.col - 1].is_alphanumeric() {
            self.col -= 1;
        }
        while self.col > 0 && line[self.col - 1].is_alphanumeric() {
            self.col -= 1;
        }
    }

    fn word_right(&mut self) {
        let line = &self.lines[self.row];
        if self.col == line.len() {
            if self.row + 1 < self.lines.len() {
                self.row += 1;
                self.col = 0;
            }
            return;
        }
        while self.col < line.len() && !line[self.col].is_alphanumeric() {
            self.col += 1;
        }
        while self.col < line.len() && line[self.col].is_alphanumeric() {
            self.col += 1;
        }
    }

    /// Shows history entry `at` (None: the input from before browsing).
    fn recall(&mut self, at: Option<usize>) {
        if self.browsing.is_none() {
            self.draft = Some(self.text());
        }
        let text = match at {
            Some(i) => self.history[i].clone(),
            None => self.draft.take().unwrap_or_default(),
        };
        self.set_text(&text);
        self.browsing = at;
    }

    pub fn key(&mut self, key: Key) -> Edit {
        let last = self.lines.len() - 1;
        match key {
            Key::Char(c) => {
                self.insert(&c.to_string());
                self.edited()
            }
            Key::Paste(text) => {
                self.insert(&text);
                self.edited()
            }
            Key::Tab => {
                self.insert("\t");
                self.edited()
            }
            Key::Enter if self.row == last => Edit::Submit { force: false },
            // As SSMS's Execute: F5, Ctrl+E.
            Key::CtrlEnter | Key::F5 | Key::Ctrl('e') => Edit::Submit { force: true },
            Key::Enter | Key::ShiftEnter => {
                self.newline();
                self.edited()
            }
            Key::Backspace => {
                if self.col > 0 {
                    self.col -= 1;
                    self.lines[self.row].remove(self.col);
                } else if self.row > 0 {
                    let line = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                    self.lines[self.row].extend(line);
                } else {
                    return Edit::None;
                }
                self.edited()
            }
            Key::Delete => {
                if self.col < self.lines[self.row].len() {
                    self.lines[self.row].remove(self.col);
                } else if self.row < last {
                    let line = self.lines.remove(self.row + 1);
                    self.lines[self.row].extend(line);
                } else {
                    return Edit::None;
                }
                self.edited()
            }
            Key::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                }
                Edit::Changed
            }
            Key::Right => {
                if self.col < self.lines[self.row].len() {
                    self.col += 1;
                } else if self.row < last {
                    self.row += 1;
                    self.col = 0;
                }
                Edit::Changed
            }
            Key::WordLeft => {
                self.word_left();
                Edit::Changed
            }
            Key::WordRight => {
                self.word_right();
                Edit::Changed
            }
            Key::Home | Key::Ctrl('a') => {
                self.col = 0;
                Edit::Changed
            }
            Key::End => {
                self.col = self.lines[self.row].len();
                Edit::Changed
            }
            // Up and down move between the lines; past the first or last
            // (or while browsing), through the history.
            Key::Up if self.row > 0 && self.browsing.is_none() => {
                self.row -= 1;
                self.col = self.col.min(self.lines[self.row].len());
                Edit::Changed
            }
            Key::Up => {
                let at = match self.browsing {
                    Some(0) => return Edit::None,
                    Some(i) => i - 1,
                    None if self.history.is_empty() => return Edit::None,
                    None => self.history.len() - 1,
                };
                self.recall(Some(at));
                Edit::Changed
            }
            Key::Down if self.row < last && self.browsing.is_none() => {
                self.row += 1;
                self.col = self.col.min(self.lines[self.row].len());
                Edit::Changed
            }
            Key::Down => match self.browsing {
                Some(i) if i + 1 < self.history.len() => {
                    self.recall(Some(i + 1));
                    Edit::Changed
                }
                Some(_) => {
                    self.recall(None);
                    Edit::Changed
                }
                None => Edit::None,
            },
            Key::Ctrl('c') => Edit::Interrupt,
            Key::Ctrl('d') if self.is_empty() => Edit::Exit,
            Key::Ctrl('d') => self.key(Key::Delete),
            Key::Ctrl('l') => Edit::ClearScreen,
            Key::Ctrl('u') => {
                self.lines[self.row].drain(..self.col);
                self.col = 0;
                self.edited()
            }
            Key::Ctrl('k') => {
                let col = self.col;
                self.lines[self.row].truncate(col);
                self.edited()
            }
            Key::Ctrl('w') => {
                let end = self.col;
                self.word_left();
                if self.col < end && self.row < self.lines.len() {
                    let row = self.row;
                    self.lines[row].drain(self.col..end);
                }
                self.edited()
            }
            // Esc: clears the input.
            Key::Esc => {
                self.set_text("");
                self.edited()
            }
            Key::Ctrl(_) => Edit::None,
        }
    }

    /// The terminal's rows each line starts at (from the first line's),
    /// the rows in all, and whether the last line fills its last row
    /// exactly (then a new row is begun after it, for the cursor).
    fn layout(&self, prompt: usize) -> (Vec<usize>, usize, bool) {
        let mut starts = Vec::with_capacity(self.lines.len());
        let mut row = 0;
        let mut exact = false;
        for line in &self.lines {
            starts.push(row);
            let x = prompt + chars_width(line);
            exact = x > 0 && x.is_multiple_of(self.width);
            row += x.div_ceil(self.width).max(1);
        }
        (starts, row + usize::from(exact), exact)
    }

    /// Where the cursor is on the terminal: row (from the first line's),
    /// column.
    fn cursor(&self, prompt: usize, starts: &[usize]) -> (usize, usize) {
        let x = prompt + chars_width(&self.lines[self.row][..self.col]);
        (starts[self.row] + x / self.width, x % self.width)
    }

    /// Draws the input again from its first row, the cursor where it is.
    pub fn draw(&mut self, prompt: &Prompt, out: &mut String) {
        if self.cursor_row > 0 {
            out.push_str(&format!("\x1b[{}A", self.cursor_row));
        }
        out.push_str("\r\x1b[J");
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push_str("\r\n");
            }
            out.push_str(if i == 0 { &prompt.first } else { &prompt.more });
            for &c in line {
                if c == '\t' {
                    out.push_str(&" ".repeat(TAB));
                } else {
                    out.push(c);
                }
            }
        }
        let (starts, rows, exact) = self.layout(prompt.width);
        if exact {
            out.push_str("\r\n");
        }
        let (row, col) = self.cursor(prompt.width, &starts);
        let end = rows - 1;
        if end > row {
            out.push_str(&format!("\x1b[{}A", end - row));
        }
        out.push('\r');
        if col > 0 {
            out.push_str(&format!("\x1b[{col}C"));
        }
        self.cursor_row = row;
    }

    /// Moves below the input, for what comes after it.
    pub fn leave(&mut self, prompt: &Prompt, out: &mut String) {
        let (_, rows, _) = self.layout(prompt.width);
        let down = rows - 1 - self.cursor_row.min(rows - 1);
        if down > 0 {
            out.push_str(&format!("\x1b[{down}B"));
        }
        out.push_str("\r\n");
        self.cursor_row = 0;
    }

    /// The terminal is `width` wide now; it rewrapped what it shows.
    pub fn resize(&mut self, width: usize, prompt: &Prompt) {
        self.width = width.max(10);
        let (starts, _, _) = self.layout(prompt.width);
        self.cursor_row = self.cursor(prompt.width, &starts).0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_come_from_bytes_split_anywhere() {
        let mut keys = Keys::default();
        let mut got = keys.feed(b"se\xc5");
        got.extend(keys.feed(b"\xa1\x1b["));
        got.extend(keys.feed(b"1;5D\x1b[27;5;13~\x1b[27;2;13~\r\x03\x7f\x1b[3~\x1bOH\x1b[A\x1b[15~"));
        assert_eq!(
            got,
            [
                Key::Char('s'), Key::Char('e'), Key::Char('š'), Key::WordLeft, Key::CtrlEnter, Key::ShiftEnter, Key::Enter,
                Key::Ctrl('c'), Key::Backspace, Key::Delete, Key::Home, Key::Up, Key::F5,
            ]
        );
        // Ctrl+letters through modifyOtherKeys; Esc alone.
        assert_eq!(keys.feed(b"\x1b[27;5;108~"), [Key::Ctrl('l')]);
        assert_eq!(keys.feed(b"\x1b"), [Key::Esc]);
    }

    #[test]
    fn a_bracketed_paste_is_one_key_even_in_pieces() {
        let mut keys = Keys::default();
        let mut got = keys.feed(b"x\x1b[200~select 1;\r\nselect 2;\x1b[2");
        got.extend(keys.feed(b"01~y"));
        assert_eq!(got, [Key::Char('x'), Key::Paste("select 1;\r\nselect 2;".into()), Key::Char('y')]);
    }

    fn typed(editor: &mut Editor, keys: &[Key]) -> Vec<Edit> {
        keys.iter().cloned().map(|k| editor.key(k)).collect()
    }

    #[test]
    fn enter_on_the_last_line_submits_elsewhere_it_splits() {
        let mut e = Editor::new(Vec::new(), 80);
        e.insert("select 1\nfrom t");
        assert_eq!(e.key(Key::Enter), Edit::Submit { force: false });
        typed(&mut e, &[Key::Up, Key::End]);
        assert_eq!(e.key(Key::Enter), Edit::Changed);
        assert_eq!(e.text(), "select 1\n\nfrom t");
        assert_eq!(e.key(Key::CtrlEnter), Edit::Submit { force: true });
        assert_eq!(e.key(Key::F5), Edit::Submit { force: true });
        assert_eq!(e.key(Key::Ctrl('e')), Edit::Submit { force: true });
        typed(&mut e, &[Key::Backspace]);
        assert_eq!(e.text(), "select 1\nfrom t");
        assert_eq!(e.key(Key::ShiftEnter), Edit::Changed);
        assert_eq!(e.text(), "select 1\n\nfrom t");
    }

    #[test]
    fn editing_keys_move_and_delete() {
        let mut e = Editor::new(Vec::new(), 80);
        e.insert("select name from t");
        typed(&mut e, &[Key::WordLeft, Key::WordLeft, Key::Ctrl('w')]);
        assert_eq!(e.text(), "select from t");
        typed(&mut e, &[Key::Home, Key::Delete, Key::Char('S'), Key::End, Key::Backspace, Key::Ctrl('u')]);
        assert_eq!(e.text(), "");
        e.insert("a\nb");
        typed(&mut e, &[Key::Home, Key::Backspace]);
        assert_eq!(e.text(), "ab");
        assert_eq!(e.key(Key::Esc), Edit::Changed);
        assert!(e.is_empty());
        assert_eq!(e.key(Key::Ctrl('d')), Edit::Exit);
    }

    #[test]
    fn up_and_down_go_through_lines_then_history() {
        let mut e = Editor::new(vec!["select 1;".into(), "select 2\nfrom t;".into()], 80);
        e.insert("dra");
        typed(&mut e, &[Key::Up]);
        assert_eq!(e.text(), "select 2\nfrom t;");
        // Browsing: up goes on through the history, not the lines.
        typed(&mut e, &[Key::Up]);
        assert_eq!(e.text(), "select 1;");
        assert_eq!(e.key(Key::Up), Edit::None);
        typed(&mut e, &[Key::Down, Key::Down]);
        assert_eq!(e.text(), "dra", "back to what was typed");
        // An entry edited is input like any other.
        typed(&mut e, &[Key::Up, Key::Char('x'), Key::Up]);
        assert_eq!(e.text(), "select 2\nfrom t;x");
    }

    #[test]
    fn the_input_is_drawn_after_the_prompt_and_the_cursor_put_back() {
        let prompt = Prompt { first: "db> ".into(), more: "…> ".into(), width: 4 };
        let mut e = Editor::new(Vec::new(), 10);
        e.insert("abcdef\nxy");
        let mut out = String::new();
        e.draw(&prompt, &mut out);
        // The first line fills its row exactly (4 + 6); the second is on
        // the next. The cursor is at the end of the second.
        assert_eq!(out, "\r\x1b[Jdb> abcdef\r\n…> xy\r\x1b[6C");
        typed(&mut e, &[Key::Up, Key::Home]);
        let mut out = String::new();
        e.draw(&prompt, &mut out);
        assert!(out.starts_with("\x1b[1A\r\x1b[J"), "{out:?}");
        assert!(out.ends_with("\x1b[1A\r\x1b[4C"), "{out:?}");
        // Leaving: down to the last row, then a new line.
        let mut out = String::new();
        e.leave(&prompt, &mut out);
        assert_eq!(out, "\x1b[1B\r\n");
        // A last line filling its row: a row is begun for the cursor.
        let mut e = Editor::new(Vec::new(), 10);
        e.insert("abcdef");
        let mut out = String::new();
        e.draw(&prompt, &mut out);
        assert_eq!(out, "\r\x1b[Jdb> abcdef\r\n\r");
    }
}
