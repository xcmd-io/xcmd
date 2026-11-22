//! A one-line text being typed, with a caret and a selection: the quick
//! search box (in Search and in Filter mode).

/// Text, the caret's position in it, and where a selection started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEdit {
    text: String,
    /// Byte offset, always on a character boundary.
    caret: usize,
    /// The other end of the selection (the caret is one end), if any.
    anchor: Option<usize>,
}

impl LineEdit {
    /// `text`, with the caret at its end.
    pub fn new(text: &str) -> Self {
        LineEdit { text: text.to_owned(), caret: text.len(), anchor: None }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The caret's byte offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The text before the caret (to place the caret when drawing).
    pub fn before_caret(&self) -> &str {
        &self.text[..self.caret]
    }

    /// The selected bytes, start before end; None when nothing is selected.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.caret).then(|| (a.min(self.caret), a.max(self.caret)))
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.selection().map(|(a, b)| &self.text[a..b])
    }

    /// Types `s` at the caret, in place of the selection (control
    /// characters are dropped).
    pub fn insert(&mut self, s: &str) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        self.delete_selection();
        self.text.insert_str(self.caret, &s);
        self.caret += s.len();
    }

    /// Deletes the selection, or else the character before the caret;
    /// false if there was nothing to delete.
    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let Some(c) = self.text[..self.caret].chars().next_back() else { return false };
        self.caret -= c.len_utf8();
        self.text.remove(self.caret);
        true
    }

    /// Deletes the selection, or else the character after the caret; false
    /// if there was nothing to delete.
    pub fn delete(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret == self.text.len() {
            return false;
        }
        self.text.remove(self.caret);
        true
    }

    /// Ctrl+Backspace: deletes the selection, or else back to the start of
    /// the word before the caret; false if there was nothing to delete.
    pub fn delete_word_left(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let end = self.caret;
        self.word_left(false);
        self.text.replace_range(self.caret..end, "");
        self.caret != end
    }

    /// Ctrl+Del: deletes the selection, or else up to the end of the word
    /// after the caret; false if there was nothing to delete.
    pub fn delete_word_right(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let start = self.caret;
        self.word_right(false);
        let end = self.caret;
        self.text.replace_range(start..end, "");
        self.caret = start;
        start != end
    }

    /// Removes the selected text and returns it (for Ctrl+X).
    pub fn cut(&mut self) -> Option<String> {
        let text = self.selected_text()?.to_owned();
        self.delete_selection();
        Some(text)
    }

    fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else {
            self.anchor = None;
            return false;
        };
        self.text.replace_range(a..b, "");
        self.caret = a;
        self.anchor = None;
        true
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.text.len();
    }

    /// Puts the caret at byte `pos` (a click), or with `select` extends the
    /// selection to it (Shift+click, a drag).
    pub fn set_caret(&mut self, pos: usize, select: bool) {
        let mut pos = pos.min(self.text.len());
        while !self.text.is_char_boundary(pos) {
            pos -= 1;
        }
        self.go(pos, select);
    }

    fn go(&mut self, to: usize, select: bool) {
        if select {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = to;
    }

    /// ← (with Shift: selecting). Without Shift a selection collapses to
    /// its start.
    pub fn left(&mut self, select: bool) {
        if let (false, Some((a, _))) = (select, self.selection()) {
            return self.go(a, false);
        }
        let to = self.text[..self.caret].chars().next_back().map_or(self.caret, |c| self.caret - c.len_utf8());
        self.go(to, select);
    }

    /// → (with Shift: selecting). Without Shift a selection collapses to
    /// its end.
    pub fn right(&mut self, select: bool) {
        if let (false, Some((_, b))) = (select, self.selection()) {
            return self.go(b, false);
        }
        let to = self.text[self.caret..].chars().next().map_or(self.caret, |c| self.caret + c.len_utf8());
        self.go(to, select);
    }

    pub fn home(&mut self, select: bool) {
        self.go(0, select);
    }

    pub fn end(&mut self, select: bool) {
        self.go(self.text.len(), select);
    }

    /// Ctrl+←: to the start of the word before the caret.
    pub fn word_left(&mut self, select: bool) {
        let before = &self.text[..self.caret];
        let trimmed = before.trim_end_matches(|c: char| !c.is_alphanumeric());
        let to = trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| !c.is_alphanumeric())
            .map_or(0, |(i, c)| i + c.len_utf8());
        self.go(to, select);
    }

    /// Ctrl+→: to the end of the word after the caret.
    pub fn word_right(&mut self, select: bool) {
        let after = &self.text[self.caret..];
        let skip = after.len() - after.trim_start_matches(|c: char| !c.is_alphanumeric()).len();
        let rest = &after[skip..];
        let word = rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
        self.go(self.caret + skip + word, select);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_moving() {
        let mut e = LineEdit::new("čaj");
        assert_eq!(e.before_caret(), "čaj");
        e.left(false);
        e.left(false);
        e.insert("X");
        assert_eq!(e.text(), "čXaj");
        assert_eq!(e.before_caret(), "čX");
        assert!(e.backspace() && e.backspace());
        assert_eq!(e.text(), "aj");
        assert!(!e.backspace(), "nothing before the caret");
        assert!(e.delete());
        assert_eq!(e.text(), "j");
        e.end(false);
        assert!(!e.delete(), "nothing after the caret");
        e.home(false);
        e.insert("a\tb");
        assert_eq!(e.text(), "abj", "control characters are dropped");
        e.right(false);
        e.right(false);
        e.right(false);
        assert_eq!(e.before_caret(), "abj", "stops at the end");
    }

    #[test]
    fn selecting() {
        let mut e = LineEdit::new("report.pdf");
        assert_eq!(e.selection(), None);
        e.left(true);
        e.left(true);
        e.left(true);
        assert_eq!(e.selected_text(), Some("pdf"));
        e.insert("txt");
        assert_eq!(e.text(), "report.txt", "typing replaces the selection");
        assert_eq!(e.selection(), None);

        e.home(true);
        assert_eq!(e.selected_text(), Some("report.txt"), "Shift+Home from the end");
        e.right(false);
        assert_eq!((e.caret(), e.selection()), (10, None), "→ collapses to the end");
        e.word_left(true);
        assert_eq!(e.selected_text(), Some("txt"));
        e.left(false);
        assert_eq!((e.before_caret(), e.selection()), ("report.", None), "← collapses to the start");

        e.select_all();
        assert_eq!(e.cut().as_deref(), Some("report.txt"));
        assert!(e.is_empty() && e.cut().is_none());

        let mut e = LineEdit::new("žltý kôň");
        e.set_caret(1, false); // inside "ž": moved back to its start
        assert_eq!(e.caret(), 0);
        e.set_caret(6, true);
        assert_eq!(e.selected_text(), Some("žltý"));
        assert!(e.backspace());
        assert_eq!(e.text(), " kôň", "Backspace deletes the selection");
        e.set_caret(2, false);
        e.set_caret(4, true);
        assert!(e.delete());
        assert_eq!(e.text(), " kň", "and so does Del");
    }

    #[test]
    fn deleting_words() {
        let mut e = LineEdit::new("my notes-2026.txt");
        assert!(e.delete_word_left());
        assert_eq!(e.text(), "my notes-2026.");
        assert!(e.delete_word_left());
        assert_eq!(e.text(), "my notes-", "the dot goes with the word before it");
        e.home(false);
        assert!(!e.delete_word_left(), "nothing before the caret");
        assert!(e.delete_word_right());
        assert_eq!((e.text(), e.caret()), (" notes-", 0));
        assert!(e.delete_word_right());
        assert_eq!(e.text(), "-", "the space goes with the word after it");
        e.end(false);
        assert!(!e.delete_word_right(), "nothing after the caret");
        let mut e = LineEdit::new("žltý kôň");
        e.set_caret(2, false);
        e.set_caret(4, true);
        assert!(e.delete_word_left());
        assert_eq!(e.text(), "žý kôň", "a selection is deleted, nothing more");
        assert!(e.delete_word_left());
        assert_eq!(e.text(), "ý kôň");
    }

    #[test]
    fn word_jumps() {
        let mut e = LineEdit::new("my notes-2026.txt");
        e.word_left(false);
        assert_eq!(e.before_caret(), "my notes-2026.");
        e.word_left(false);
        assert_eq!(e.before_caret(), "my notes-");
        e.word_left(false);
        e.word_left(false);
        assert_eq!(e.before_caret(), "");
        e.word_left(false);
        assert_eq!(e.before_caret(), "");
        e.word_right(false);
        assert_eq!(e.before_caret(), "my");
        e.word_right(false);
        assert_eq!(e.before_caret(), "my notes");
        e.end(false);
        e.word_right(false);
        assert_eq!(e.before_caret(), "my notes-2026.txt");
        let mut e = LineEdit::new("žltý kôň");
        e.word_left(false);
        assert_eq!(e.before_caret(), "žltý ");
    }
}
