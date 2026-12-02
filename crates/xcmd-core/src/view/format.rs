//! Display-only indentation, retaining the byte offsets of every source character.
//! Parser states cross source lines and block boundaries. Work is bounded per
//! frame; jumping ahead reads only the prefix needed to establish its state.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use super::doc::{Doc, BLOCK};
use super::text::{self, Cell, RowLayout, TextError};

mod script;

const FRAME_BYTES: usize = 2 * BLOCK;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CELLS: usize = 8 * BLOCK;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatKind { Json, Xml, Html, Css, Script, Jsx }

impl FormatKind {
    pub fn language(language: &str) -> Option<Self> {
        match language {
            "json" | "jsonc" => Some(Self::Json),
            "xml" => Some(Self::Xml),
            "html" => Some(Self::Html),
            "css" => Some(Self::Css),
            "javascript" | "typescript" => Some(Self::Script),
            "jsx" | "tsx" => Some(Self::Jsx),
            _ => None,
        }
    }
}

pub(super) struct Formatter {
    pub kind: FormatKind,
    states: BTreeMap<u64, State>,
    frontier: (u64, State),
    rows: HashMap<u64, Arc<RowLayout>>,
    cached: usize,
    budget: usize,
}

impl Formatter {
    pub fn new(kind: FormatKind) -> Self {
        let state = State::default();
        Self { kind, states: BTreeMap::from([(0, state.clone())]), frontier: (0, state),
            rows: HashMap::new(), cached: 0, budget: FRAME_BYTES }
    }

    pub fn begin_frame(&mut self) { self.budget = FRAME_BYTES; }

    pub fn grow(&mut self, unchanged: u64) {
        self.rows.retain(|&at, lay| at < unchanged && at + u64::from(lay.len) <= unchanged);
        self.cached = self.rows.values().map(|lay| {
            lay.cells.len() * std::mem::size_of::<Cell>() + lay.breaks.len() * std::mem::size_of::<usize>()
        }).sum();
        self.states.retain(|&at, _| at <= unchanged);
        if self.frontier.0 > unchanged {
            let (&at, state) = self.states.iter().next_back().expect("initial formatting state");
            self.frontier = (at, state.clone());
        }
    }

    pub fn layout(&mut self, doc: &mut Doc, row: u64, raw: RowLayout) -> Result<Arc<RowLayout>, TextError> {
        if let Some(lay) = self.rows.get(&row) { return Ok(lay.clone()); }
        let (&mut_at, state) = self.states.range(..=row).next_back().expect("initial formatting state");
        let (mut at, mut state) = if self.frontier.0 <= row && self.frontier.0 >= mut_at {
            self.frontier.clone()
        } else { (mut_at, state.clone()) };
        loop {
            if self.budget == 0 { return Err(TextError::Pending); }
            let source = if at == row { raw.clone() } else {
                let bytes = text::row_bytes(doc, at)?;
                text::layout(doc, &bytes)
            };
            let next = doc.next_row(at)?;
            let peek = if source.content == source.len && source.cells.last().is_some_and(|c| c.ch == '<') && next.is_some() {
                let end = (at + u64::from(source.len) + 2 * doc.encoding().unit() as u64).min(doc.len());
                doc.encoding().decode(&doc.bytes(at + u64::from(source.len), end)?).chars().next()
            } else { None };
            self.budget = self.budget.saturating_sub(source.len as usize);
            let lay = Arc::new(state.format(self.kind, source, peek));
            let weight = lay.cells.len() * std::mem::size_of::<Cell>() + lay.breaks.len() * std::mem::size_of::<usize>();
            if self.cached + weight > CACHE_BYTES { self.rows.clear(); self.cached = 0; }
            self.cached += weight;
            self.rows.insert(at, lay.clone());
            if let Some(next) = next {
                if Doc::block_of(next) != Doc::block_of(at) { self.states.insert(next, state.clone()); }
                if next >= self.frontier.0 { self.frontier = (next, state.clone()); }
                if at == row { return Ok(lay); }
                at = next;
            } else {
                let end = at + u64::from(lay.len);
                if end >= self.frontier.0 { self.frontier = (end, state.clone()); }
                if end % BLOCK as u64 == 0 { self.states.insert(end, state.clone()); }
                if at != row && end == row { at = row; continue; }
                return Ok(lay);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default] Text,
    String, Slash, LineComment, BlockComment, Tag, Comment, DtdComment, Cdata, Raw,
}

#[derive(Clone, Debug)]
struct State {
    depth: usize,
    mode: Mode,
    escaped: bool,
    quote: Option<char>,
    last: char,
    line_start: bool,
    pending: bool,
    tag: String,
    prefix: String,
    closing: bool,
    slash: bool,
    dtd: usize,
    raw: Option<String>,
    tail: String,
    has_text: bool,
    inline: bool,
    css_groups: usize,
    script: script::Script,
}

impl Default for State {
    fn default() -> Self {
        Self { depth: 0, mode: Mode::Text, escaped: false, quote: None, last: '\0',
            line_start: true, pending: false, tag: String::new(), prefix: String::new(),
            closing: false, slash: false, dtd: 0, raw: None, tail: String::new(),
            has_text: false, inline: false, css_groups: 0, script: script::Script::default() }
    }
}

struct Writer {
    cells: Vec<Cell>,
    breaks: Vec<usize>,
    start: usize,
    pending: bool,
    indent: bool,
    remaining: usize,
}

impl Writer {
    fn new(n: usize, indent: bool, pending: bool) -> Self {
        Self { cells: Vec::with_capacity(n), breaks: Vec::new(), start: 0,
            pending, indent, remaining: n }
    }

    fn newline(&mut self) { self.pending = true; }

    fn token(&mut self, cell: Cell, depth: usize, space: bool) {
        if self.pending {
            if self.cells.len() > self.start {
                self.start = self.cells.len();
                self.breaks.push(self.start);
            }
            self.pending = false;
            self.indent = true;
        }
        let n = if self.cells.len() == self.start && self.indent { depth.saturating_mul(2).min(128) }
            else { usize::from(space) };
        let room = MAX_CELLS.saturating_sub(self.cells.len() + self.remaining);
        self.cells.extend(std::iter::repeat_n(Cell { ch: ' ', at: cell.at, synthetic: true }, n.min(room)));
        self.raw(cell);
    }

    fn raw(&mut self, cell: Cell) {
        self.cells.push(cell);
        self.remaining = self.remaining.saturating_sub(1);
    }
}

impl State {
    fn format(&mut self, kind: FormatKind, source: RowLayout, peek: Option<char>) -> RowLayout {
        if source.len == 0 { return source; }
        if self.line_start && self.mode == Mode::Text {
            self.has_text = false;
            self.inline = false;
        }
        let mut w = Writer::new(source.cells.len(), self.line_start, !self.line_start && self.pending);
        match kind {
            FormatKind::Json => self.json(&source.cells, &mut w),
            FormatKind::Css => self.css(&source.cells, &mut w),
            FormatKind::Script | FormatKind::Jsx => self.script.format(&source.cells, kind == FormatKind::Jsx, peek, &mut w),
            FormatKind::Xml | FormatKind::Html => self.markup(kind, &source.cells, peek, &mut w),
        }
        self.line_start = source.content < source.len;
        if self.line_start { self.script.end_line(); }
        self.pending = w.pending;
        if self.line_start && matches!(self.mode, Mode::LineComment | Mode::Slash) { self.mode = Mode::Text; }
        RowLayout { cells: w.cells, breaks: w.breaks, content: source.content, len: source.len }
    }

    fn json(&mut self, cells: &[Cell], w: &mut Writer) {
        let mut space = false;
        for (i, &cell) in cells.iter().enumerate() {
            let c = cell.ch;
            if self.mode == Mode::Slash {
                self.mode = match c { '/' => Mode::LineComment, '*' => Mode::BlockComment, _ => Mode::Text };
                if self.mode != Mode::Text { w.raw(cell); self.last = c; continue; }
            }
            match self.mode {
                Mode::String => {
                    w.raw(cell);
                    if self.escaped { self.escaped = false; }
                    else if c == '\\' { self.escaped = true; }
                    else if c == '"' { self.mode = Mode::Text; self.last = c; }
                }
                Mode::LineComment => w.raw(cell),
                Mode::BlockComment => {
                    w.raw(cell);
                    if self.last == '*' && c == '/' { self.mode = Mode::Text; }
                    self.last = c;
                }
                _ => match c {
                    c if c.is_whitespace() => space = true,
                    '"' => {
                        w.token(cell, self.depth, (space || self.last == ':') && !matches!(self.last, '{' | '[' | ',' | '\0'));
                        self.mode = Mode::String; self.escaped = false; space = false;
                    }
                    '{' | '[' => {
                        w.token(cell, self.depth, self.last == ':');
                        self.depth = self.depth.saturating_add(1);
                        self.last = c; w.newline(); space = false;
                    }
                    '}' | ']' => {
                        self.depth = self.depth.saturating_sub(1);
                        if matches!((self.last, c), ('{', '}') | ('[', ']')) { w.pending = false; }
                        else { w.newline(); }
                        w.token(cell, self.depth, false); self.last = c; space = false;
                    }
                    ',' => {
                        w.token(cell, self.depth, false); w.newline(); self.last = c; space = false;
                    }
                    ':' => {
                        w.token(cell, self.depth, false); self.last = c; space = true;
                    }
                    _ => {
                        w.token(cell, self.depth, space || self.last == ':');
                        if c == '/' {
                            match cells.get(i + 1).map(|c| c.ch) {
                                Some('/') => self.mode = Mode::LineComment,
                                Some('*') => self.mode = Mode::BlockComment,
                                None => self.mode = Mode::Slash,
                                _ => {}
                            }
                        }
                        self.last = c; space = false;
                    }
                },
            }
        }
    }

    fn css(&mut self, cells: &[Cell], w: &mut Writer) {
        for &cell in cells {
            let c = cell.ch;
            if self.mode == Mode::Slash {
                self.mode = if c == '*' { Mode::BlockComment } else { Mode::Text };
                if self.mode == Mode::BlockComment {
                    w.raw(cell); self.last = '\0'; continue;
                }
            }
            if self.mode == Mode::BlockComment {
                w.raw(cell);
                if self.last == '*' && c == '/' { self.mode = Mode::Text; }
                self.last = c;
                continue;
            }
            if self.mode == Mode::String {
                w.raw(cell);
                if self.escaped { self.escaped = false; }
                else if c == '\\' { self.escaped = true; }
                else if Some(c) == self.quote { self.mode = Mode::Text; }
            } else if self.escaped {
                w.token(cell, self.depth, false);
                self.escaped = false;
            } else {
                match c {
                    c if c.is_whitespace() => {
                        if !w.pending && w.cells.len() > w.start { w.raw(cell); }
                        else { w.remaining = w.remaining.saturating_sub(1); }
                    }
                    '"' | '\'' => {
                        w.token(cell, self.depth, false);
                        self.quote = Some(c); self.mode = Mode::String;
                    }
                    '\\' => {
                        w.token(cell, self.depth, false); self.escaped = true;
                    }
                    '/' => {
                        w.token(cell, self.depth, false); self.mode = Mode::Slash;
                    }
                    '(' | '[' => {
                        w.token(cell, self.depth, false); self.css_groups += 1;
                    }
                    ')' | ']' => {
                        w.token(cell, self.depth, false);
                        self.css_groups = self.css_groups.saturating_sub(1);
                    }
                    '{' if self.css_groups == 0 => {
                        w.token(cell, self.depth, !self.last.is_whitespace());
                        self.depth = self.depth.saturating_add(1); w.newline();
                    }
                    '}' if self.css_groups == 0 => {
                        self.depth = self.depth.saturating_sub(1); w.newline();
                        w.token(cell, self.depth, false); w.newline();
                    }
                    ';' if self.css_groups == 0 => {
                        w.token(cell, self.depth, false); w.newline();
                    }
                    _ => w.token(cell, self.depth, false),
                }
            }
            self.last = c;
        }
    }

    fn markup(&mut self, kind: FormatKind, cells: &[Cell], peek: Option<char>, w: &mut Writer) {
        for (i, &cell) in cells.iter().enumerate() {
            let c = cell.ch;
            match self.mode {
                Mode::Raw => {
                    let name = self.raw.as_deref().expect("raw element");
                    let end = format!("</{name}");
                    if self.tail.eq_ignore_ascii_case(&end) && (c == '>' || c.is_ascii_whitespace()) {
                        self.depth = self.depth.saturating_sub(1);
                        self.closing = true;
                        self.tag = name.to_owned();
                        self.raw = None; self.mode = Mode::Tag; self.quote = None;
                        self.prefix = end; self.slash = false; self.dtd = 0;
                        w.raw(cell);
                        if c == '>' { self.finish_tag(kind); }
                    } else {
                        w.raw(cell);
                        self.tail.push(c);
                        while self.tail.chars().count() > end.len() {
                            let first = self.tail.chars().next().expect("tail").len_utf8();
                            self.tail.drain(..first);
                        }
                    }
                }
                Mode::Comment | Mode::DtdComment | Mode::Cdata => {
                    w.raw(cell);
                    self.tail.push(c);
                    let end = if self.mode == Mode::Cdata { "]]>" } else { "-->" };
                    if self.tail.ends_with(end) {
                        self.mode = if self.mode == Mode::DtdComment { Mode::Tag } else { Mode::Text };
                        self.has_text = false;
                        self.tail.clear();
                    }
                    while self.tail.len() > 12 {
                        let first = self.tail.chars().next().expect("tail").len_utf8();
                        self.tail.drain(..first);
                    }
                }
                Mode::Tag => {
                    w.raw(cell);
                    if let Some(q) = self.quote {
                        if c == q { self.quote = None; }
                        continue;
                    }
                    self.tail.push(c);
                    while self.tail.chars().count() > 4 {
                        let first = self.tail.chars().next().expect("tail").len_utf8();
                        self.tail.drain(..first);
                    }
                    if self.dtd > 0 && self.tail.ends_with("<!--") {
                        self.mode = Mode::DtdComment; self.tail.clear(); continue;
                    }
                    if self.prefix.len() < 128 { self.prefix.push(c); }
                    if self.prefix == "<!--" { self.mode = Mode::Comment; self.tail.clear(); continue; }
                    if self.prefix == "<![CDATA[" { self.mode = Mode::Cdata; self.tail.clear(); continue; }
                    if c == '"' || c == '\'' { self.quote = Some(c); }
                    else if c == '[' && self.prefix.starts_with("<!") { self.dtd += 1; }
                    else if c == ']' && self.dtd > 0 { self.dtd -= 1; }
                    else if c == '>' && self.dtd == 0 { self.finish_tag(kind); }
                    else if !c.is_whitespace() { self.slash = c == '/'; }
                    if self.tag.is_empty() {
                        let name = self.prefix.trim_start_matches('<').trim_start_matches('/');
                        if name.ends_with(|c: char| c.is_whitespace() || matches!(c, '/' | '>')) {
                            self.tag = name.split(|c: char| c.is_whitespace() || matches!(c, '/' | '>'))
                                .next().unwrap_or("").to_ascii_lowercase();
                        }
                    }
                }
                _ if c == '<' => {
                    let next = cells.get(i + 1).map(|c| c.ch).or(peek);
                    self.closing = next == Some('/');
                    if self.closing { self.depth = self.depth.saturating_sub(1); }
                    let name: String = cells[i + 1..].iter().skip(usize::from(self.closing))
                        .map(|c| c.ch).take_while(|c| c.is_alphanumeric() || matches!(c, '-' | ':' | '_')).collect();
                    let inline = kind == FormatKind::Html && inline_tag(&name);
                    if !self.has_text && !self.inline && !inline { w.newline(); }
                    w.token(cell, self.depth, false);
                    self.mode = Mode::Tag; self.prefix = "<".into(); self.tag.clear();
                    self.quote = None; self.slash = false; self.dtd = 0; self.tail.clear();
                }
                _ if c.is_whitespace() && !self.has_text && !self.inline => {
                    w.remaining = w.remaining.saturating_sub(1);
                }
                _ => {
                    w.token(cell, self.depth, false);
                    self.has_text |= !c.is_whitespace();
                }
            }
        }
    }

    fn finish_tag(&mut self, kind: FormatKind) {
        if self.tag.is_empty() {
            self.tag = self.prefix.trim_start_matches('<').trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || matches!(c, '/' | '>'))
                .next().unwrap_or("").to_ascii_lowercase();
        }
        let special = self.prefix.starts_with("<!") || self.prefix.starts_with("<?");
        let void = kind == FormatKind::Html && void_tag(&self.tag);
        if !self.closing && !self.slash && !special && !void { self.depth = self.depth.saturating_add(1); }
        self.mode = Mode::Text;
        self.has_text = false;
        self.inline = kind == FormatKind::Html && inline_tag(&self.tag);
        if kind == FormatKind::Html && !self.closing && !self.slash
            && matches!(self.tag.as_str(), "script" | "style" | "pre" | "textarea")
        {
            self.raw = Some(self.tag.clone()); self.tail.clear(); self.mode = Mode::Raw;
        }
    }
}

fn void_tag(name: &str) -> bool {
    matches!(name, "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta" | "param" | "source" | "track" | "wbr")
}

fn inline_tag(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "a" | "abbr" | "b" | "bdi" | "bdo" | "br" | "cite" | "code"
        | "del" | "em" | "i" | "img" | "input" | "kbd" | "label" | "mark" | "q" | "s" | "samp"
        | "small" | "span" | "strong" | "sub" | "sup" | "time" | "u" | "var" | "wbr")
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::doc::Missing;
    use super::super::encoding::Encoding;

    fn doc(bytes: &[u8], encoding: Encoding) -> Doc {
        let mut doc = Doc::new(bytes.len() as u64, encoding);
        for (i, chunk) in bytes.chunks(BLOCK).enumerate() { doc.insert(i as u64, chunk.into()); }
        doc
    }

    fn shown(doc: &mut Doc, kind: FormatKind) -> String {
        let mut out = String::new();
        let mut row = 0;
        loop {
            doc.begin_format_frame(Some(kind));
            let lay = loop {
                match text::row_layout(doc, row) {
                    Ok(lay) => break lay,
                    Err(TextError::Pending) => doc.begin_format_frame(Some(kind)),
                    Err(e) => panic!("formatting failed: {e:?}"),
                }
            };
            for i in 0..lay.lines(None) {
                if i > 0 { out.push('\n'); }
                out.extend(lay.cells[lay.line_range(i, None)].iter().map(|c| c.ch));
            }
            if lay.content < lay.len { out.push('\n'); }
            match doc.next_row(row).unwrap() {
                Some(next) => row = next,
                None => break,
            }
        }
        out
    }

    #[test]
    fn json_preserves_source_lines_strings_and_byte_offsets() {
        let input = "{\"a\":\r\n{\"b\":[1,2]},\r\n\r\n\"empty\":{}}\r\n";
        let mut d = doc(input.as_bytes(), Encoding::Utf8);
        let output = shown(&mut d, FormatKind::Json);
        assert_eq!(output, "{\n  \"a\":\n  {\n    \"b\": [\n      1,\n      2\n    ]\n  },\n\n  \"empty\": {}\n}\n");
        let escaped = r#"{"s":"{} [,] \"quoted\" \\ end"}"#;
        assert!(shown(&mut doc(escaped.as_bytes(), Encoding::Utf8), FormatKind::Json)
            .contains(r#""s": "{} [,] \"quoted\" \\ end""#));
        assert_eq!(d.bytes(0, d.len()).unwrap(), input.as_bytes());
        let lay = text::row_layout(&mut d, 0).unwrap();
        assert!(lay.cells.windows(2).all(|p| p[0].at <= p[1].at));
        d.begin_format_frame(None);
        assert_eq!(text::row_layout(&mut d, 0).unwrap().lines(None), 1);
    }

    #[test]
    fn markup_indents_elements_and_protects_special_contents() {
        let input = "<?xml version=\"1.0\"?>\n<root><item a=\"x > y\">value</item><!--literal <x>--><![CDATA[a<b>{}]]><empty/></root>\n";
        let output = shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Xml);
        assert_eq!(output, "<?xml version=\"1.0\"?>\n<root>\n  <item a=\"x > y\">value</item>\n  <!--literal <x>-->\n  <![CDATA[a<b>{}]]>\n  <empty/>\n</root>\n");
        let dtd = "<!DOCTYPE root [<!-- ]> protected --> <!ELEMENT root ANY>]><root><child/></root>";
        assert_eq!(shown(&mut doc(dtd.as_bytes(), Encoding::Utf8), FormatKind::Xml),
            "<!DOCTYPE root [<!-- ]> protected --> <!ELEMENT root ANY>]>\n<root>\n  <child/>\n</root>");
        let html = "<html><head><style>a>b{color:red}\n x{y:z}</style></head><body><p>Hi <b>world</b>!</p><br><pre>x<y\n z</pre><textarea>a <b> b</textarea></body></html>";
        let output = shown(&mut doc(html.as_bytes(), Encoding::Utf8), FormatKind::Html);
        assert!(output.contains("<style>a>b{color:red}\n x{y:z}</style>"));
        assert!(output.contains("<p>Hi <b>world</b>!</p>"));
        assert!(output.contains("<pre>x<y\n z</pre>"));
        assert!(output.contains("<textarea>a <b> b</textarea>"));
        assert!(output.ends_with("\n  </body>\n</html>"), "void and raw elements must not increase following indentation: {output}");
    }

    #[test]
    fn html_indents_source_lines_after_inline_elements_and_text() {
        let input = "<html><body>\n\t<span class=\"controls\">\n\t\t<input />\n\t\t<span><span></span></span>\n\t</span>\n\t<div>\n\t\tUsername:\n\t\t<input />\n\t\t<textarea></textarea>\n\t</div>\n\t<script src=\"app.js\"></script>\n\t<script src=\"other.js\"></script>\n</body></html>\n";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Html),
            "<html>\n  <body>\n    <span class=\"controls\">\n      <input />\n      <span><span></span></span>\n    </span>\n    <div>\n      Username:\n      <input />\n      <textarea></textarea>\n    </div>\n    <script src=\"app.js\"></script>\n    <script src=\"other.js\"></script>\n  </body>\n</html>\n");
    }

    #[test]
    fn css_indents_rules_and_declarations_without_splitting_protected_tokens() {
        let input = "@media (width > 1px){a:hover, b[data-x=\";{}\"]{color:red;\n\nbackground:url(data:image/svg+xml;base64,abc);content:'a;{}\\'b';/* ;{} */--value:fn([a;b]);}}\n";
        let mut d = doc(input.as_bytes(), Encoding::Utf8);
        assert_eq!(shown(&mut d, FormatKind::Css),
            "@media (width > 1px) {\n  a:hover, b[data-x=\";{}\"] {\n    color:red;\n\n    background:url(data:image/svg+xml;base64,abc);\n    content:'a;{}\\'b';\n    /* ;{} */--value:fn([a;b]);\n  }\n}\n");
        assert_eq!(d.bytes(0, d.len()).unwrap(), input.as_bytes());
        let escaped = r".a\{b{--text:\;;color:red}";
        assert_eq!(shown(&mut doc(escaped.as_bytes(), Encoding::Utf8), FormatKind::Css),
            ".a\\{b {\n  --text:\\;;\n  color:red\n}");
    }

    #[test]
    fn css_protected_state_survives_source_lines_and_block_boundaries() {
        let input = format!("a{{/*{}\n ;{{}} */content:\"{};{{}}\";background:url({};{{}});color:red}}",
            "x".repeat(BLOCK - 4), "y".repeat(BLOCK), "z".repeat(BLOCK));
        let output = shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Css);
        assert!(output.contains(&format!("/*{}\n ;{{}} */", "x".repeat(BLOCK - 4))));
        assert!(output.contains(&format!("content:\"{};{{}}\";", "y".repeat(BLOCK))));
        assert!(output.contains(&format!("background:url({};{{}});", "z".repeat(BLOCK))));
        assert!(output.ends_with("\n  color:red\n}"));
    }

    #[test]
    fn scripts_indent_blocks_objects_and_keep_literals_and_for_headers() {
        let input = "function f(x:number){for(let i=0;i<2;i++){const o={a:1,b:\";{}\"};if(x)/[{};]/.test('x');}return `a ${`nested ${x}`} {};`;\n\n}\n";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Script),
            "function f(x:number){\n  for(let i=0;i<2;i++){\n    const o={\n      a:1,\n      b:\";{}\"\n    };\n    if(x)/[{};]/.test('x');\n  }\n  return `a ${`nested ${x}`} {};`;\n\n}\n");
        let source = "const ratio=12/3;/* ;{} */const rx=/a\\/[{}]/g;// };\nconst next=1;\n";
        let mut d = doc(source.as_bytes(), Encoding::Utf8);
        assert_eq!(shown(&mut d, FormatKind::Script),
            "const ratio=12/3;\n/* ;{} */const rx=/a\\/[{}]/g;\n// };\nconst next=1;\n");
        assert_eq!(d.bytes(0, d.len()).unwrap(), source.as_bytes());
        let input = "const n=1+/[{};]/.test(x);i++/2;if(x){} /a{2}/.test(x);";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Script),
            "const n=1+/[{};]/.test(x);\ni++/2;\nif(x){\n}\n/a{2}/.test(x);");
    }

    #[test]
    fn jsx_and_tsx_indent_elements_and_keep_text_and_embedded_expressions() {
        let input = "const View=(p:Props)=>{const id=<T,>(v:T)=>v;return <><div title=\";{}\">Hello {p.name}<Item value={{a:1}} />!</div></>;};const end=1;";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Jsx),
            "const View=(p:Props)=>{\n  const id=<T,>(v:T)=>v;\n  return <>\n    <div title=\";{}\">Hello {p.name}<Item value={{a:1}} />!</div>\n  </>;\n};\nconst end=1;");
        let input = "function f(){return <div>\n  Keep this text {items.map(x => <b>{x}</b>)}\n</div>;}const done=true;";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Jsx),
            "function f(){\n  return <div>\n  Keep this text {items.map(x => <b>{x}</b>)}\n  </div>;\n}\nconst done=true;");
        let input = "function F(){return <div title=\"a,b\">(text)</div>;}";
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Jsx),
            "function F(){\n  return <div title=\"a,b\">(text)</div>;\n}");
        let input = r#"function F(){return <div title="C:\"><span /></div>;}"#;
        assert_eq!(shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Jsx),
            "function F(){\n  return <div title=\"C:\\\">\n    <span />\n  </div>;\n}");
    }

    #[test]
    fn script_literals_and_comments_cross_artificial_block_boundaries() {
        for (prefix, suffix) in [
            ("const x=`", "${`nested ${value}`} {};`;const done=1;"),
            ("const x=/", "[{};]/;const done=1;"),
            ("/*", "*/const done=1;"),
            ("const x=<div>", "{value}<span>;</span></div>;const done=1;"),
        ] {
            let input = format!("{prefix}{}{suffix}", "a".repeat(BLOCK + 17));
            let output = shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Jsx);
            assert!(output.contains(&"a".repeat(BLOCK + 17)));
            assert!(output.ends_with("const done=1;"), "{prefix}");
            assert_eq!(output.matches('\n').count(), usize::from(prefix != "/*"), "{prefix}");
        }
    }

    #[test]
    fn deeply_nested_scripts_keep_tokens_across_checkpoints_and_drop_safely() {
        let input = format!("{}x();{}", "{".repeat(BLOCK + 16), "}".repeat(BLOCK + 16));
        let output = shown(&mut doc(input.as_bytes(), Encoding::Utf8), FormatKind::Script);
        assert_eq!(output.chars().filter(|c| !c.is_whitespace()).collect::<String>(), input);
    }

    #[test]
    fn formatted_navigation_maps_back_to_utf16_source_characters() {
        let input = "{\"name\":[\"ž\",2]}";
        let bytes: Vec<_> = input.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut d = doc(&bytes, Encoding::Utf16Le);
        d.begin_format_frame(Some(FormatKind::Json));
        let value = input.find('ž').unwrap() as u64 * 2;
        let place = text::place(&mut d, value, None).unwrap();
        assert_eq!(place.pos.sub, 2);
        assert_eq!(text::offset_in(&mut d, place.pos, place.col, None).unwrap(), value);
        let next = text::vertical(&mut d, value, 1, place.col, None).unwrap();
        assert_eq!(d.encoding().decode(&d.bytes(next, next + 2).unwrap()), "2");
        let lay = text::row_layout(&mut d, 0).unwrap();
        for cell in lay.cells.iter().filter(|c| !c.synthetic) {
            assert_eq!(d.encoding().decode(&d.bytes(u64::from(cell.at), u64::from(cell.at) + 2).unwrap()).chars().next(), Some(cell.ch));
        }
        assert!(text::left(&mut d, value).unwrap() < value);
        assert_eq!(text::scroll(&mut d, text::TextPos::default(), 2, Some(8)).missing, None);
    }

    #[test]
    fn parser_state_crosses_blocks_without_reading_the_whole_file() {
        let mut input = "{\"s\":\"".to_owned();
        input.push_str(&"a".repeat(BLOCK + 13));
        input.push_str("\",\"x\":[1,2]}\n");
        input.push_str(&" ".repeat(3 * BLOCK));
        let mut d = Doc::new(input.len() as u64, Encoding::Utf8);
        d.insert(0, input.as_bytes()[..BLOCK].into());
        d.begin_format_frame(Some(FormatKind::Json));
        let first = text::row_layout(&mut d, 0).unwrap();
        assert_eq!(first.lines(None), 2);
        assert!(!d.is_known(1));
        assert_eq!(text::row_layout(&mut d, BLOCK as u64), Err(TextError::Read(Missing(1))));
        d.insert(1, input.as_bytes()[BLOCK..2 * BLOCK].into());
        let second = text::row_layout(&mut d, BLOCK as u64).unwrap();
        let tail: String = second.cells.iter().map(|c| c.ch).collect();
        assert!(tail.starts_with(&"a".repeat(19)));
        assert!(tail.contains("\"x\": ["));
        assert_eq!(second.lines(None), 6);
        assert!(!d.is_known(2));
        let xml = format!("<root><item note=\"{}> quoted\"/><after/></root>\n", "x".repeat(BLOCK + 3));
        let output = shown(&mut doc(xml.as_bytes(), Encoding::Utf8), FormatKind::Xml);
        assert!(output.contains(&format!("note=\"{}> quoted\"", "x".repeat(BLOCK + 3))));
        assert!(output.ends_with("\n  <after/>\n</root>\n"), "quoted attributes must not change the nesting state");
        let comment = format!("{{/*{}*/\"a\":1}}\n", "<\"{}>, ".repeat(BLOCK / 7 + 1));
        let output = shown(&mut doc(comment.as_bytes(), Encoding::Utf8), FormatKind::Json);
        assert!(output.contains(&format!("/*{}*/", "<\"{}>, ".repeat(BLOCK / 7 + 1))));
    }

    #[test]
    fn formatting_yields_and_resumes_and_cached_rows_reset_on_encoding_changes() {
        let input = format!("{{\n{}\"z\":2\n}}\n", "\"a\":1,\n".repeat(40_000));
        let mut d = doc(input.as_bytes(), Encoding::Utf8);
        d.begin_format_frame(Some(FormatKind::Json));
        let last = d.row_start(d.len() - 1).unwrap();
        assert_eq!(text::row_layout(&mut d, last), Err(TextError::Pending));
        let mut frames = 1;
        loop {
            d.begin_format_frame(Some(FormatKind::Json));
            frames += 1;
            match text::row_layout(&mut d, last) {
                Ok(lay) => { assert_eq!(lay.cells.iter().map(|c| c.ch).collect::<String>(), "}"); break; }
                Err(TextError::Pending) => assert!(frames < 5),
                Err(e) => panic!("{e:?}"),
            }
        }
        let mut d = doc("{\"s\":\"é\"}".as_bytes(), Encoding::Utf8);
        let utf8 = shown(&mut d, FormatKind::Json);
        d.set_encoding(Encoding::Windows1252);
        assert_ne!(shown(&mut d, FormatKind::Json), utf8);
    }

    #[test]
    fn growing_files_keep_formatted_whole_blocks_and_reparse_the_old_tail() {
        let old = format!("{{\"s\":\"{}\"}}\n", "a".repeat(BLOCK + 13));
        let mut d = doc(old.as_bytes(), Encoding::Utf8);
        d.begin_format_frame(Some(FormatKind::Json));
        let first = text::row_layout(&mut d, 0).unwrap();
        text::row_layout(&mut d, BLOCK as u64).unwrap();
        let grown = format!("{old}{{\"n\":3}}\n");
        d.grow(grown.len() as u64);
        d.insert(1, grown.as_bytes()[BLOCK..].into());
        d.begin_format_frame(Some(FormatKind::Json));
        assert!(Arc::ptr_eq(&first, &text::row_layout(&mut d, 0).unwrap()));
        let new = text::row_layout(&mut d, old.len() as u64).unwrap();
        let lines: Vec<String> = (0..new.lines(None))
            .map(|i| new.cells[new.line_range(i, None)].iter().map(|c| c.ch).collect()).collect();
        assert_eq!(lines, ["{", "  \"n\": 3", "}"]);

        let old = format!("{{{}\n", " ".repeat(BLOCK - 2));
        let mut d = doc(old.as_bytes(), Encoding::Utf8);
        d.begin_format_frame(Some(FormatKind::Json));
        assert!(text::row_layout(&mut d, BLOCK as u64).unwrap().cells.is_empty());
        let tail = "\"x\":1\n}\n";
        d.grow((old.len() + tail.len()) as u64);
        d.insert(1, tail.as_bytes().into());
        d.begin_format_frame(Some(FormatKind::Json));
        let new = text::row_layout(&mut d, BLOCK as u64).unwrap();
        assert_eq!(new.cells.iter().map(|c| c.ch).collect::<String>(), "  \"x\": 1");
    }
}
