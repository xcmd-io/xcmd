use super::{Cell, Writer};
use std::sync::Arc;

// Checkpoints share nesting prefixes rather than copying the entire parser stack.
#[derive(Clone, Debug)]
struct Stack<T> {
    top: Option<Arc<Node<T>>>,
    len: usize,
}

#[derive(Debug)]
struct Node<T> {
    value: T,
    next: Option<Arc<Node<T>>>,
}

impl<T> Default for Stack<T> {
    fn default() -> Self { Self { top: None, len: 0 } }
}

impl<T: Clone> Stack<T> {
    fn push(&mut self, value: T) {
        self.top = Some(Arc::new(Node { value, next: self.top.take() }));
        self.len += 1;
    }

    fn pop(&mut self) -> Option<T> {
        let top = self.top.take()?;
        self.len -= 1;
        Some(match Arc::try_unwrap(top) {
            Ok(node) => { self.top = node.next; node.value }
            Err(node) => { self.top = node.next.clone(); node.value.clone() }
        })
    }

    fn last(&self) -> Option<&T> { self.top.as_ref().map(|n| &n.value) }
    fn len(&self) -> usize { self.len }
}

impl<T> Drop for Stack<T> {
    fn drop(&mut self) {
        let mut next = self.top.take();
        while let Some(node) = next {
            match Arc::try_unwrap(node) {
                Ok(node) => next = node.next,
                Err(_) => break,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum Mode {
    #[default] Code,
    String(char),
    Template,
    Slash(bool),
    LineComment,
    BlockComment(bool),
    Regex(bool),
    JsxTag { first: bool, closing: bool, slash: bool },
    JsxText,
}

#[derive(Clone, Debug)]
struct Group {
    close: char,
    resume: Option<Mode>,
    control: bool,
    commas: bool,
    parentheses: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Script {
    mode: Mode,
    string_return: Mode,
    escaped: bool,
    dollar: bool,
    expression: bool,
    word: String,
    control: bool,
    groups: Stack<Group>,
    opaque: usize,
    jsx_depth: usize,
    jsx_roots: Stack<usize>,
    depth: usize,
    after_brace: bool,
    last: char,
    sign: Option<(char, bool)>,
    jsx_has_text: bool,
    jsx_text: Stack<bool>,
}

impl Default for Script {
    fn default() -> Self {
        Self { mode: Mode::Code, string_return: Mode::Code, escaped: false, dollar: false,
            expression: true, word: String::new(), control: false, groups: Stack::default(),
            opaque: 0, jsx_depth: 0, jsx_roots: Stack::default(), depth: 0, after_brace: false,
            last: '\0', sign: None, jsx_has_text: false, jsx_text: Stack::default() }
    }
}

impl Script {
    pub fn format(&mut self, cells: &[Cell], jsx: bool, peek: Option<char>, w: &mut Writer) {
        let leading_tag = cells.iter().find(|c| !c.ch.is_whitespace()).is_some_and(|c| c.ch == '<');
        for (i, &cell) in cells.iter().enumerate() {
            let c = cell.ch;
            if let Mode::Slash(regex) = self.mode {
                self.mode = match c {
                    '/' => Mode::LineComment,
                    '*' => Mode::BlockComment(false),
                    _ if regex => Mode::Regex(false),
                    _ => Mode::Code,
                };
                if matches!(c, '/' | '*') { w.raw(cell); continue; }
            }
            match self.mode {
                Mode::LineComment => w.raw(cell),
                Mode::BlockComment(star) => {
                    w.raw(cell);
                    self.mode = if star && c == '/' { Mode::Code } else { Mode::BlockComment(c == '*') };
                }
                Mode::String(quote) => {
                    w.raw(cell);
                    if self.escaped { self.escaped = false; }
                    else if c == '\\' && !matches!(self.string_return, Mode::JsxTag { .. }) { self.escaped = true; }
                    else if c == quote { self.mode = self.string_return; }
                }
                Mode::Regex(class) => {
                    w.raw(cell);
                    if self.escaped { self.escaped = false; }
                    else if c == '\\' { self.escaped = true; }
                    else if c == '/' && !class { self.mode = Mode::Code; self.expression = false; }
                    else if c == '[' { self.mode = Mode::Regex(true); }
                    else if c == ']' { self.mode = Mode::Regex(false); }
                }
                Mode::Template => {
                    w.raw(cell);
                    if self.escaped { self.escaped = false; self.dollar = false; }
                    else if c == '\\' { self.escaped = true; self.dollar = false; }
                    else if c == '`' {
                        self.opaque -= 1; self.mode = Mode::Code; self.expression = false;
                        self.dollar = false;
                    } else if c == '{' && self.dollar {
                        self.group('}', Some(Mode::Template), false, false);
                        self.mode = Mode::Code; self.expression = true; self.dollar = false;
                    } else { self.dollar = c == '$'; }
                }
                Mode::JsxText => {
                    if c == '<' {
                        if self.jsx_roots.len() == 1 {
                            let closing = cells.get(i + 1).map(|c| c.ch).or(peek) == Some('/');
                            if !self.jsx_has_text { w.newline(); }
                            let level = self.jsx_depth.saturating_sub(self.jsx_roots.last().copied().unwrap_or(0) + usize::from(closing));
                            w.token(cell, self.depth + level, false);
                        } else { w.raw(cell); }
                        self.mode = Self::tag();
                    } else if c == '{' {
                        w.raw(cell);
                        self.group('}', Some(Mode::JsxText), false, false);
                        self.mode = Mode::Code; self.expression = true;
                        self.jsx_has_text = true;
                    } else if c.is_whitespace() && w.cells.len() == w.start
                        && leading_tag
                        && self.jsx_roots.len() == 1
                    { w.remaining = w.remaining.saturating_sub(1); }
                    else { w.raw(cell); self.jsx_has_text |= !c.is_whitespace(); }
                }
                Mode::JsxTag { first, closing, slash } => {
                    w.raw(cell);
                    match c {
                        '"' | '\'' => {
                            self.string_return = Mode::JsxTag { first: false, closing, slash: false };
                            self.mode = Mode::String(c);
                        }
                        '{' => {
                            self.group('}', Some(Mode::JsxTag { first: false, closing, slash: false }), false, false);
                            self.mode = Mode::Code; self.expression = true;
                        }
                        '>' => {
                            if closing {
                                self.jsx_depth = self.jsx_depth.saturating_sub(1);
                                self.jsx_has_text = self.jsx_text.pop().unwrap_or(false);
                            } else if !slash {
                                self.jsx_depth += 1;
                                self.jsx_text.push(self.jsx_has_text); self.jsx_has_text = false;
                            }
                            if self.jsx_roots.last() == Some(&self.jsx_depth) {
                                self.jsx_roots.pop(); self.opaque -= 1;
                                self.mode = Mode::Code; self.expression = false;
                            } else { self.mode = Mode::JsxText; }
                        }
                        _ => self.mode = Mode::JsxTag {
                            first: false, closing: closing || (first && c == '/'), slash: c == '/',
                        },
                    }
                }
                Mode::Code => {
                    let identifier = c.is_alphanumeric() || matches!(c, '_' | '$');
                    if !identifier { self.end_word(); }
                    if c.is_whitespace() {
                        self.sign = None;
                        if self.opaque > 0 || (!w.pending && w.cells.len() > w.start) { w.raw(cell); }
                        else { w.remaining = w.remaining.saturating_sub(1); }
                        continue;
                    }
                    if self.after_brace {
                        if matches!(c, ';' | ',' | ')' | ']' | '.' | '(' | '?' | ':') { w.pending = false; }
                        self.after_brace = false;
                    }
                    if identifier {
                        self.emit(cell, w);
                        if self.word.len() < 32 { self.word.push(c); }
                        self.expression = false;
                        self.last = c; self.sign = None;
                        continue;
                    }
                    if !matches!(c, '+' | '-') { self.sign = None; }
                    match c {
                        '"' | '\'' => {
                            self.emit(cell, w);
                            self.string_return = Mode::Code; self.mode = Mode::String(c);
                            self.expression = false; self.escaped = false;
                        }
                        '`' => {
                            self.emit(cell, w);
                            self.opaque += 1; self.mode = Mode::Template; self.dollar = false;
                        }
                        '/' => {
                            self.emit(cell, w); self.mode = Mode::Slash(self.expression);
                            self.expression = true;
                        }
                        '<' if jsx && self.expression && Self::jsx_start(&cells[i + 1..], peek) => {
                            self.emit(cell, w);
                            self.opaque += 1; self.jsx_roots.push(self.jsx_depth);
                            self.jsx_has_text = false;
                            self.mode = Self::tag();
                        }
                        '(' | '[' | '{' => {
                            self.emit(cell, w);
                            let object = c == '{' && self.expression && !self.control && !matches!(self.last, '\0' | '>');
                            self.group(match c { '(' => ')', '[' => ']', _ => '}' }, None,
                                c == '(' && self.control || c == '{' && !object, object);
                            if c == '{' && self.opaque == 0 { self.depth += 1; w.newline(); }
                            self.expression = true;
                            self.control = false;
                        }
                        ')' | ']' | '}' => {
                            let group = if self.groups.last().is_some_and(|g| g.close == c) { self.groups.pop() } else { None };
                            if c == '}' && group.as_ref().is_some_and(|g| g.resume.is_none()) && self.opaque == 0 {
                                self.depth = self.depth.saturating_sub(1); w.newline();
                            }
                            self.emit(cell, w);
                            self.expression = group.as_ref().is_some_and(|g| g.control);
                            self.control = self.expression;
                            if let Some(resume) = group.and_then(|g| g.resume) {
                                self.mode = resume;
                                if matches!(resume, Mode::JsxText) { self.jsx_has_text = true; }
                            }
                            else if c == '}' && self.opaque == 0 {
                                w.newline(); self.after_brace = true;
                            }
                        }
                        ';' | ',' => {
                            self.emit(cell, w);
                            if self.opaque == 0 && (c == ';' && !self.in_parentheses()
                                || c == ',' && self.groups.last().is_some_and(|g| g.commas))
                            { w.newline(); }
                            self.expression = true;
                        }
                        _ => {
                            self.emit(cell, w);
                            if matches!(c, '+' | '-') {
                                if let Some((_, before)) = self.sign.filter(|(sign, _)| *sign == c) {
                                    self.expression = before; self.sign = None;
                                } else {
                                    self.sign = Some((c, self.expression)); self.expression = true;
                                }
                            } else { self.expression = c != '.'; }
                        }
                    }
                    self.last = c;
                }
                Mode::Slash(_) => unreachable!(),
            }
        }
    }

    pub fn end_line(&mut self) {
        self.end_word();
        if matches!(self.mode, Mode::LineComment | Mode::Slash(_)) { self.mode = Mode::Code; }
    }

    fn emit(&self, cell: Cell, w: &mut Writer) {
        if self.opaque > 0 { w.raw(cell); } else { w.token(cell, self.depth, false); }
    }

    fn group(&mut self, close: char, resume: Option<Mode>, control: bool, commas: bool) {
        let parentheses = close == ')' || close != '}' && self.in_parentheses();
        self.groups.push(Group { close, resume, control, commas, parentheses });
    }

    fn in_parentheses(&self) -> bool {
        self.groups.last().is_some_and(|g| g.parentheses)
    }

    fn end_word(&mut self) {
        if self.word.is_empty() { return; }
        self.control = matches!(self.word.as_str(), "if" | "while" | "for" | "switch" | "catch" | "with");
        self.expression = self.control || matches!(self.word.as_str(),
            "return" | "throw" | "yield" | "await" | "typeof" | "void" | "delete" | "new"
            | "case" | "else" | "do" | "in" | "of" | "instanceof");
        self.word.clear();
    }

    fn tag() -> Mode { Mode::JsxTag { first: true, closing: false, slash: false } }

    fn jsx_start(rest: &[Cell], peek: Option<char>) -> bool {
        let next = rest.first().map(|c| c.ch).or(peek);
        if !next.is_some_and(|c| c.is_alphabetic() || c == '>') { return false; }
        // A TSX generic arrow's parameter list is not a JSX element.
        if let Some(end) = rest.iter().take(256).position(|c| c.ch == '>') {
            let prefix: String = rest[..end].iter().map(|c| c.ch).collect();
            if !prefix.contains(['=', '"', '\'', '{'])
                && (prefix.contains(',') || prefix.split_whitespace().any(|word| word == "extends"))
            { return false; }
        }
        true
    }
}
