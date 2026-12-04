//! Editing a piece of text: a caret that moves (arrows, Home, End, Ctrl
//! for whole words), Shift to select, Ctrl+A, cut, copy and paste, and its
//! own undo while it's being typed. Used by text drawn on a capture and by
//! the text fields in Flatshot's panels.
//!
//! Positions are byte offsets on grapheme boundaries, so the caret never
//! lands inside a character or between a letter and its accent.

use unicode_segmentation::UnicodeSegmentation;

use crate::keys::KeyPress;
use crate::keyseq::{key, sym};
use crate::render::text::CaretStop;

/// Which adjacent grapheme the caret belongs to when one byte offset has two visual positions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Affinity {
    BeforeNext,
    #[default]
    AfterPrevious,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caret {
    pub index: usize,
    pub affinity: Affinity,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextEdit {
    pub text: String,
    /// where the caret is
    pub cursor: usize,
    affinity: Affinity,
    /// the other end of the selection (== cursor: none)
    pub anchor: usize,
    undo: Vec<(String, Caret)>,
    redo: Vec<(String, Caret)>,
    /// the last change was typing (undone a word at a time)
    typing: bool,
    /// A single line (a text field): Enter isn't a new line.
    pub single_line: bool,
    /// Longest allowed text, in characters (0: any).
    pub max_chars: usize,
}

const ANNOTATION_CHARS: usize = 4096;
const HISTORY_BYTES: usize = 256 * 1024;

/// What a key did to the text.
#[derive(Clone, Debug, PartialEq)]
pub enum KeyResult {
    /// Not for the text (a Ctrl shortcut it has no use for: undo, save...).
    Ignored,
    /// Used (moved the caret, typed, ...).
    Used,
    /// Enter or Esc: finished.
    Commit,
    /// Copy this to the clipboard (Ctrl+C / Ctrl+X); already handled.
    Copy(String),
    /// Paste from the clipboard: the caller fetches it and calls `insert`.
    Paste,
}

/// Measurements the caret needs for moving up and down a line.
pub trait Measure {
    /// The width of `s` (one line).
    fn width(&self, s: &str) -> f32;

    fn caret_runs(&self, line: &str, visit: &mut dyn FnMut(&[CaretStop])) {
        let mut x = 0.0;
        let mut stops = vec![(0, x)];
        for (offset, grapheme) in line.grapheme_indices(true) {
            x += self.width(grapheme);
            stops.push((offset + grapheme.len(), x));
        }
        visit(&stops);
    }
}

impl<F: Fn(&str) -> f32> Measure for F {
    fn width(&self, s: &str) -> f32 {
        self(s)
    }
}

impl TextEdit {
    pub fn new(text: &str) -> TextEdit {
        TextEdit { text: text.to_string(), cursor: text.len(), anchor: text.len(), ..Default::default() }
    }

    pub fn annotation(text: &str) -> TextEdit {
        let mut edit = TextEdit { max_chars: ANNOTATION_CHARS, ..Default::default() };
        edit.set_text(text);
        edit
    }

    pub fn single_line(text: &str, max_chars: usize) -> TextEdit {
        TextEdit { single_line: true, max_chars, ..TextEdit::new(text) }
    }

    pub fn lines(&self) -> Vec<&str> {
        self.text.split('\n').collect()
    }

    pub fn selection(&self) -> (usize, usize) {
        (self.cursor.min(self.anchor), self.cursor.max(self.anchor))
    }

    pub fn selected(&self) -> &str {
        let (a, b) = self.selection();
        &self.text[a..b]
    }

    pub fn has_selection(&self) -> bool {
        self.cursor != self.anchor
    }

    fn clamp(&mut self) {
        let n = self.text.len();
        self.cursor = self.boundary(self.cursor.min(n));
        self.anchor = self.boundary(self.anchor.min(n));
    }

    /// The nearest grapheme boundary at or before `i`.
    fn boundary(&self, i: usize) -> usize {
        if i >= self.text.len() {
            return self.text.len();
        }
        let mut best = 0;
        for (b, _) in self.text.grapheme_indices(true) {
            if b > i {
                break;
            }
            best = b;
        }
        best
    }

    /// The nearest grapheme boundary at or after `i`.
    fn boundary_up(&self, i: usize) -> usize {
        let b = self.boundary(i);
        if b == i { b } else { self.next(b) }
    }

    fn prev(&self, i: usize) -> usize {
        self.text[..i].grapheme_indices(true).next_back().map(|(b, _)| b).unwrap_or(0)
    }

    fn next(&self, i: usize) -> usize {
        self.text[i..].graphemes(true).next().map(|g| i + g.len()).unwrap_or(self.text.len())
    }

    /// (row, byte column within the row) of a position.
    pub fn row_col(&self, index: usize) -> (usize, usize) {
        let before = &self.text[..index.min(self.text.len())];
        let row = before.matches('\n').count();
        let col = before.len() - before.rfind('\n').map(|p| p + 1).unwrap_or(0);
        (row, col)
    }

    /// The position at (row, byte column), clamped to the text.
    pub fn index(&self, row: usize, col: usize) -> usize {
        let lines = self.lines();
        let row = row.min(lines.len().saturating_sub(1));
        let start: usize = lines[..row].iter().map(|l| l.len() + 1).sum();
        let line = lines.get(row).copied().unwrap_or("");
        self.boundary(start + col.min(line.len()))
    }

    fn push_history(history: &mut Vec<(String, Caret)>, text: &str, cursor: Caret) {
        let mut bytes = text.len();
        let keep = history
            .iter()
            .rev()
            .take(199)
            .take_while(|entry| {
                bytes = bytes.saturating_add(entry.0.len());
                bytes <= HISTORY_BYTES
            })
            .count();
        history.drain(..history.len() - keep);
        if text.len() <= HISTORY_BYTES {
            history.push((text.to_owned(), cursor));
        }
    }

    fn caret(&self) -> Caret {
        Caret { index: self.cursor, affinity: self.affinity }
    }

    fn snapshot(&mut self, typing: bool) {
        if !(typing && self.typing) {
            let caret = self.caret();
            Self::push_history(&mut self.undo, &self.text, caret);
        }
        self.redo.clear();
        self.typing = typing;
    }

    /// Type `s` over the selection.
    pub fn insert(&mut self, s: &str) {
        self.clamp();
        let (a, b) = self.selection();
        let room =
            if self.max_chars == 0 { usize::MAX } else { self.max_chars.saturating_sub(self.text[..a].chars().count() + self.text[b..].chars().count()) };
        let s: String = s.chars().take(room).map(|c| if self.single_line && matches!(c, '\n' | '\r') { ' ' } else { c }).collect();
        if s.is_empty() {
            return;
        }
        let typing = s != " " && s != "\n" && s.chars().count() == 1;
        self.snapshot(typing);
        self.text.replace_range(a..b, &s);
        // After what was typed, and what it joined with: a mark that comes
        // first (Arabic's number signs) makes one character with the next.
        self.affinity = Affinity::AfterPrevious;
        self.cursor = self.boundary_up(a + s.len());
        self.anchor = self.cursor;
    }

    fn delete(&mut self, a: usize, b: usize) {
        if a == b {
            return;
        }
        self.snapshot(false);
        self.text.replace_range(a..b, "");
        // (where it was, or before what the two sides now make together)
        self.affinity = Affinity::AfterPrevious;
        self.cursor = self.boundary(a);
        self.anchor = self.cursor;
    }

    /// Move the caret to `index`; with `select`, extend the selection.
    pub fn place(&mut self, index: usize, select: bool) {
        let affinity = match index.cmp(&self.cursor) {
            std::cmp::Ordering::Less => Affinity::BeforeNext,
            std::cmp::Ordering::Greater => Affinity::AfterPrevious,
            std::cmp::Ordering::Equal => self.affinity,
        };
        self.place_caret(Caret { index, affinity }, select);
    }

    pub fn place_caret(&mut self, caret: Caret, select: bool) {
        self.clamp();
        self.affinity = caret.affinity;
        self.cursor = self.boundary(caret.index.min(self.text.len()));
        if !select {
            self.anchor = self.cursor;
        }
        self.typing = false;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
        self.affinity = Affinity::AfterPrevious;
    }

    pub fn set_text(&mut self, text: &str) {
        self.text = if self.max_chars > 0 { text.chars().take(self.max_chars).collect() } else { text.to_owned() };
        self.cursor = self.text.len();
        self.affinity = Affinity::AfterPrevious;
        self.anchor = self.cursor;
    }

    fn word_left(&self, mut i: usize) -> usize {
        let t = &self.text;
        while i > 0 && t[..i].chars().next_back().is_some_and(char::is_whitespace) {
            i = self.prev(i);
        }
        while i > 0 && t[..i].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
            i = self.prev(i);
        }
        i
    }

    fn word_right(&self, mut i: usize) -> usize {
        let t = &self.text;
        let n = t.len();
        while i < n && t[i..].chars().next().is_some_and(char::is_whitespace) {
            i = self.next(i);
        }
        while i < n && t[i..].chars().next().is_some_and(|c| !c.is_whitespace()) {
            i = self.next(i);
        }
        i
    }

    /// Undo (or redo) the last change to the text; false if there's none.
    pub fn undo_edit(&mut self, redo: bool) -> bool {
        let caret = self.caret();
        let (source, target) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        let Some((text, cursor)) = source.pop() else { return false };
        Self::push_history(target, &self.text, caret);
        self.text = text;
        self.cursor = cursor.index.min(self.text.len());
        self.affinity = cursor.affinity;
        self.anchor = self.cursor;
        self.typing = false;
        true
    }

    /// The visual run under x decides which side of a bidi boundary was hit.
    pub fn col_at(&self, row: usize, x: f32, m: &dyn Measure) -> Caret {
        let lines = self.lines();
        let line = lines.get(row).copied().unwrap_or("");
        let mut best = Caret::default();
        let mut best_distance = f32::INFINITY;
        m.caret_runs(line, &mut |stops| {
            let (Some(&(_, a)), Some(&(last, b))) = (stops.first(), stops.last()) else { return };
            let distance = (x - x.clamp(a.min(b), a.max(b))).abs();
            if distance < best_distance {
                best_distance = distance;
                let &(index, _) = stops.iter().min_by(|a, b| (a.1 - x).abs().total_cmp(&(b.1 - x).abs())).unwrap();
                best = Caret { index, affinity: if index == last { Affinity::AfterPrevious } else { Affinity::BeforeNext } };
            }
        });
        best
    }

    pub fn cursor_x(&self, m: &dyn Measure) -> f32 {
        let (row, col) = self.row_col(self.cursor);
        let lines = self.lines();
        let mut preferred = None;
        let mut fallback = 0.0;
        m.caret_runs(lines[row], &mut |stops| {
            if let Ok(i) = stops.binary_search_by_key(&col, |s| s.0) {
                fallback = stops[i].1;
                // At a shared boundary use the edge on the side the caret came from.
                if (i > 0 && self.affinity == Affinity::AfterPrevious) || (i + 1 < stops.len() && self.affinity == Affinity::BeforeNext) {
                    preferred = Some(fallback);
                }
            }
        });
        preferred.unwrap_or(fallback)
    }

    /// A key while typing.
    pub fn key(&mut self, press: &KeyPress, m: &dyn Measure) -> KeyResult {
        let ctrl = press.ctrl();
        let shift = press.shift();
        let alt = press.alt();
        self.clamp();
        let (a, b) = self.selection();
        let (row, _) = self.row_col(self.cursor);
        let k = press.key;
        if k == key::ESCAPE {
            return KeyResult::Commit;
        }
        if k == key::RETURN || k == key::ENTER {
            // Enter starts a new line; Ctrl+Enter finishes (as Esc or a click elsewhere does).
            if !ctrl && !self.single_line {
                self.insert("\n");
                return KeyResult::Used;
            }
            return KeyResult::Commit;
        }
        if k == key::BACKSPACE {
            let range = if a != b {
                (a, b)
            } else if ctrl {
                (self.word_left(a), a)
            } else {
                (self.prev(a), a)
            };
            self.delete(range.0, range.1);
            return KeyResult::Used;
        }
        if k == key::DELETE {
            let range = if a != b {
                (a, b)
            } else if ctrl {
                (a, self.word_right(a))
            } else {
                (a, self.next(a))
            };
            self.delete(range.0, range.1);
            return KeyResult::Used;
        }
        if k == key::LEFT {
            let to = if ctrl {
                self.word_left(self.cursor)
            } else if a != b && !shift {
                a
            } else {
                self.prev(self.cursor)
            };
            self.place(to, shift);
            return KeyResult::Used;
        }
        if k == key::RIGHT {
            let to = if ctrl {
                self.word_right(self.cursor)
            } else if a != b && !shift {
                b
            } else {
                self.next(self.cursor)
            };
            self.place(to, shift);
            return KeyResult::Used;
        }
        if k == key::HOME {
            let to = if ctrl { 0 } else { self.index(row, 0) };
            self.place(to, shift);
            return KeyResult::Used;
        }
        if k == key::END {
            let to = if ctrl {
                self.text.len()
            } else {
                let len = self.lines().get(row).map_or(0, |l| l.len());
                self.index(row, len)
            };
            self.place(to, shift);
            return KeyResult::Used;
        }
        if k == key::UP || k == key::DOWN {
            let up = k == key::UP;
            let rows = self.lines().len();
            if (up && row > 0) || (!up && row + 1 < rows) {
                let target = if up { row - 1 } else { row + 1 };
                let x = self.cursor_x(m);
                let mut hit = self.col_at(target, x, m);
                hit.index = self.index(target, hit.index);
                self.place_caret(hit, shift);
            } else {
                self.place(if up { 0 } else { self.text.len() }, shift);
            }
            return KeyResult::Used;
        }
        if ctrl && !alt {
            match k {
                key::A => {
                    self.select_all();
                    return KeyResult::Used;
                }
                key::C if a != b => return KeyResult::Copy(self.selected().to_string()),
                key::X if a != b => {
                    let s = self.selected().to_string();
                    self.delete(a, b);
                    return KeyResult::Copy(s);
                }
                key::V => return KeyResult::Paste,
                _ => return KeyResult::Ignored,
            }
        }
        if k == key::TAB || press.keysym == sym::TAB {
            return KeyResult::Used; // (not to move the focus away)
        }
        let t = &press.text;
        if !t.is_empty() && t.chars().all(|c| !c.is_control()) {
            self.insert(t);
        }
        KeyResult::Used // (any other key does nothing while typing)
    }

    /// Text from the clipboard, as Python's paste cleaned it.
    pub fn paste(&mut self, clip: &str) {
        // CRLF is the only normalization that contracts its input.
        let limit = self.max_chars.saturating_mul(2);
        let end = if limit == 0 { clip.len() } else { clip.char_indices().nth(limit).map_or(clip.len(), |(byte, _)| byte) };
        let s = clip[..end].replace("\r\n", "\n").replace('\t', "    ");
        self.insert(&s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyseq::{CTRL, SHIFT};

    fn press(k: i32, mods: i32, text: &str) -> KeyPress {
        KeyPress { key: k, mods, text: text.into(), ..Default::default() }
    }

    fn w(s: &str) -> f32 {
        s.chars().count() as f32 * 10.0
    }

    #[test]
    fn typing_and_undo() {
        let mut t = TextEdit::default();
        for ch in "hi!".chars() {
            t.key(&press(0x41, 0, &ch.to_string()), &w);
        }
        assert_eq!(t.text, "hi!");
        t.key(&press(key::BACKSPACE, 0, ""), &w);
        assert_eq!(t.text, "hi");
        assert_eq!(t.key(&press(key::RETURN, CTRL, ""), &w), KeyResult::Commit);
        assert_eq!(t.key(&press(key::ESCAPE, 0, ""), &w), KeyResult::Commit);
        // Typing is undone a word at a time.
        assert!(t.undo_edit(false));
        assert_eq!(t.text, "hi!");
        assert!(t.undo_edit(false));
        assert_eq!(t.text, "");
        assert!(t.undo_edit(true));
        assert_eq!(t.text, "hi!");
    }

    #[test]
    fn words_selection_and_lines() {
        let mut t = TextEdit::new("hello big world");
        t.key(&press(key::LEFT, CTRL, ""), &w);
        assert_eq!(t.cursor, 10);
        t.key(&press(key::LEFT, CTRL | SHIFT, ""), &w);
        assert_eq!(t.selected(), "big ");
        assert_eq!(t.key(&press(key::C, CTRL, ""), &w), KeyResult::Copy("big ".into()));
        t.key(&press(key::RETURN, 0, ""), &w);
        assert_eq!(t.text, "hello \nworld");
        t.place(t.text.len(), false);
        t.key(&press(key::UP, 0, ""), &w);
        assert_eq!(t.row_col(t.cursor), (0, 5));
        t.key(&press(key::A, CTRL, ""), &w);
        assert_eq!(t.selected(), "hello \nworld");
        assert_eq!(t.key(&press(key::Z, CTRL, ""), &w), KeyResult::Ignored);
    }

    #[test]
    fn graphemes_stay_whole() {
        let mut t = TextEdit::new("e\u{301}x");
        t.key(&press(key::LEFT, 0, ""), &w);
        t.key(&press(key::BACKSPACE, 0, ""), &w);
        assert_eq!(t.text, "x");
    }

    #[test]
    fn typing_before_what_it_joins_with() {
        // U+0600 makes one character with what follows: typing goes on after both.
        let mut t = TextEdit::new("iq");
        t.place(0, false);
        t.insert("\u{600}");
        assert_eq!((t.text.as_str(), t.cursor), ("\u{600}iq", 3));
        t.insert("x");
        assert_eq!(t.text, "\u{600}ixq");
        // Two sides that join once what's between them goes: before them.
        let mut t = TextEdit::new("\u{600}\nz");
        t.place(3, false);
        t.key(&press(key::BACKSPACE, 0, ""), &w);
        assert_eq!((t.text.as_str(), t.cursor), ("\u{600}z", 0));
    }

    #[test]
    fn annotation_limit_allows_replacing_a_selection() {
        let mut edit = TextEdit::annotation("");
        assert_eq!(edit.max_chars, ANNOTATION_CHARS);
        edit.max_chars = 4;
        edit.paste("猫a\r\nbc");
        assert_eq!(edit.text, "猫a\nb");
        edit.place(0, false);
        edit.place("猫".len(), true);
        edit.insert("字語");
        assert_eq!(edit.text, "字a\nb");
        assert!(edit.undo_edit(false));
        assert_eq!(edit.text, "猫a\nb");
    }

    #[test]
    fn single_line_limits() {
        let mut t = TextEdit::single_line("#FF", 7);
        t.insert("1234567");
        assert_eq!(t.text, "#FF1234");
        assert_eq!(t.key(&press(key::RETURN, SHIFT, ""), &w), KeyResult::Commit);
    }
}
