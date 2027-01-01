//! Popups a client can have open: pickers, prompts, confirmations, help.

use crate::keys::Action;
use crate::layout::PaneId;
use crate::proto::{Key, KeyCode, ALT, CTRL, SUPER};

pub type SessionId = u32;
pub type WindowId = u32;

pub enum Overlay {
    Help {
        scroll: u16,
    },
    Picker(Picker),
    Prompt(Prompt),
    Confirm(Confirm),
    PaneNumbers,
    /// Arrows resize and move the focused pane until Enter.
    Arrange,
    Settings(Box<crate::settings::Panel>),
    Restore(RestorePicker),
    /// Floating interactive terminal pane (scratchpad or one-off command).
    Popup {
        pane: PaneId,
        title: String,
        keep_alive: bool,
    },
    /// Quick-select overlay highlighting visible URLs, paths, IPs and git hashes.
    Hints(HintsOverlay),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickHint {
    pub key: String,
    pub text: String,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Debug)]
pub struct HintsOverlay {
    pub items: Vec<QuickHint>,
    pub typed: String,
}

const HINT_KEYS: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

/// Extract visible URLs, file paths, git hashes and IPv4 addresses from screen rows.
/// Each row tuple is `(origin_x, screen_y, text)`.
pub fn scan_quick_hints(rows: &[(u16, u16, String)]) -> Vec<QuickHint> {
    let mut raw: Vec<(String, u16, u16)> = Vec::new();
    for (ox, y, line) in rows {
        let mut idx = 0usize;
        let mut col = 0u16;
        let bytes = line.as_bytes();
        while idx < bytes.len() {
            let rest = &line[idx..];
            let ch = rest.chars().next().unwrap();
            if ch.is_whitespace() {
                idx += ch.len_utf8();
                col = col.saturating_add(1);
                continue;
            }
            let start_idx = idx;
            let start_col = col;
            while idx < bytes.len() {
                let c = line[idx..].chars().next().unwrap();
                if c.is_whitespace() {
                    break;
                }
                idx += c.len_utf8();
                col = col.saturating_add(unicode_width::UnicodeWidthChar::width(c).unwrap_or(1) as u16);
            }
            let token = &line[start_idx..idx];
            if let Some((clean, offset)) = classify_hint(token) {
                raw.push((clean, ox.saturating_add(start_col).saturating_add(offset), *y));
            }
        }
    }
    let two_char = raw.len() > HINT_KEYS.len();
    raw.into_iter()
        .take(if two_char { HINT_KEYS.len() * HINT_KEYS.len() } else { HINT_KEYS.len() })
        .enumerate()
        .map(|(i, (text, x, y))| {
            let key = if two_char {
                let a = HINT_KEYS[i / HINT_KEYS.len()] as char;
                let b = HINT_KEYS[i % HINT_KEYS.len()] as char;
                format!("{a}{b}")
            } else {
                (HINT_KEYS[i] as char).to_string()
            };
            QuickHint { key, text, x, y }
        })
        .collect()
}

fn classify_hint(raw: &str) -> Option<(String, u16)> {
    let leading = raw.bytes().take_while(|b| matches!(b, b'(' | b'[' | b'{' | b'<' | b'"' | b'\'' | b'`')).count();
    let trimmed = raw[leading..].trim_end_matches([')', ']', '}', '>', '"', '\'', '`', ',', ';', '.', '!', '?']);
    if trimmed.len() < 4 {
        return None;
    }
    let is_url = (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && trimmed.len() > 10;
    let is_path = (trimmed.starts_with("~/")
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || (trimmed.starts_with('/') && trimmed.len() > 2 && trimmed[1..].contains('/'))
        || (trimmed.contains('/')
            && !trimmed.starts_with("//")
            && trimmed.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:@~+".contains(c))
            && trimmed.split('/').count() >= 2
            && trimmed.split('/').all(|p| !p.is_empty())))
        && !is_url;
    let is_sha = (7..=40).contains(&trimmed.len())
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        && trimmed.bytes().any(|b| b.is_ascii_digit())
        && trimmed.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    let is_ipv4 = {
        let host = trimmed.split(':').next().unwrap_or("");
        let mut parts = host.split('.');
        let ok = (0..4).all(|_| parts.next().is_some_and(|p| !p.is_empty() && p.parse::<u8>().is_ok()));
        ok && parts.next().is_none()
    };
    if is_url || is_path || is_sha || is_ipv4 {
        Some((trimmed.to_string(), leading as u16))
    } else {
        None
    }
}

/// The sessions saved before a crash or reboot, to tick and bring back.
#[derive(Clone, Debug)]
pub struct RestorePicker {
    /// When the snapshot was written, in seconds since the Unix epoch.
    pub saved: u64,
    pub items: Vec<RestoreItem>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct RestoreItem {
    /// Index of the session in the restorable snapshot.
    pub index: usize,
    pub name: String,
    /// "2 windows, 3 panes"
    pub summary: String,
    /// Directory of its focused pane.
    pub place: String,
    pub checked: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Session(SessionId),
    Window(SessionId, WindowId),
    Pane(SessionId, WindowId, PaneId),
    JoinPane(SessionId, WindowId),
    Action(Action),
}

pub struct PickItem {
    pub label: String,
    /// Dimmed text after the label (path, key hint, ...).
    pub detail: String,
    pub indent: u16,
    /// Marks where the client currently is.
    pub current: bool,
    pub target: Target,
}

pub struct Picker {
    pub title: String,
    pub query: TextInput,
    pub items: Vec<PickItem>,
    /// Indices into `items` that match the query, best first.
    pub shown: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    /// The session manager: letters are commands (new, rename, kill) and
    /// filtering starts with `/`.
    pub manage: bool,
    /// The manager is taking a filter query.
    pub filtering: bool,
}

impl Picker {
    pub fn new(title: &str, items: Vec<PickItem>) -> Picker {
        let selected = items.iter().position(|i| i.current).unwrap_or(0);
        let shown = (0..items.len()).collect();
        Picker {
            title: title.to_string(),
            query: TextInput::new(),
            items,
            shown,
            selected,
            scroll: 0,
            manage: false,
            filtering: false,
        }
    }

    pub fn refilter(&mut self) {
        if self.query.as_str().trim().is_empty() {
            self.shown = (0..self.items.len()).collect();
        } else {
            let mut scored: Vec<(i32, usize)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| item_score(self.query.as_str(), item).map(|s| (s, i)))
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            self.shown = scored.into_iter().map(|(_, i)| i).collect();
        }
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn move_by(&mut self, delta: i32) {
        if self.shown.is_empty() {
            return;
        }
        let n = self.shown.len() as i32;
        self.selected = (self.selected as i32 + delta).rem_euclid(n) as usize;
    }

    pub fn current(&self) -> Option<&PickItem> {
        self.shown.get(self.selected).map(|i| &self.items[*i])
    }

    /// Keep the selected row inside a list of `height` visible rows.
    pub fn clamp_scroll(&mut self, height: usize) {
        if height == 0 {
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + height {
            self.scroll = self.selected + 1 - height;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEdit {
    Ignored,
    Moved,
    Changed,
}

/// Single-line text field with a UTF-8 byte-offset cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let pos = self.cursor.min(self.text.len());
        self.text.insert_str(pos, s);
        self.cursor = pos + s.len();
    }

    fn prev_char(&self) -> usize {
        self.text[..self.cursor].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_char(&self) -> usize {
        if self.cursor >= self.text.len() {
            return self.text.len();
        }
        let c = self.text[self.cursor..].chars().next().unwrap();
        self.cursor + c.len_utf8()
    }

    fn prev_word(&self) -> usize {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        trimmed.rfind(char::is_whitespace).map_or(0, |i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8))
    }

    fn next_word(&self) -> usize {
        let rest = &self.text[self.cursor..];
        let mut idx = 0;
        let mut chars = rest.char_indices().peekable();
        while let Some(&(_, c)) = chars.peek() {
            if !c.is_whitespace() {
                break;
            }
            idx += c.len_utf8();
            chars.next();
        }
        while let Some(&(_, c)) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            idx += c.len_utf8();
            chars.next();
        }
        self.cursor + idx
    }

    /// Apply a key to this text field.
    pub fn handle_key(&mut self, key: Key) -> TextEdit {
        self.cursor = self.cursor.min(self.text.len());
        match (key.code, key.mods) {
            (KeyCode::Char(c), mods) if mods & (CTRL | ALT | SUPER) == 0 => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                TextEdit::Changed
            }
            (KeyCode::Backspace, 0) => {
                if self.cursor > 0 {
                    let prev = self.prev_char();
                    self.text.drain(prev..self.cursor);
                    self.cursor = prev;
                }
                TextEdit::Changed
            }
            (KeyCode::Delete, 0) | (KeyCode::Char('d'), CTRL) => {
                if self.cursor < self.text.len() {
                    let next = self.next_char();
                    self.text.drain(self.cursor..next);
                }
                TextEdit::Changed
            }
            (KeyCode::Left, 0) | (KeyCode::Char('b'), CTRL) => {
                self.cursor = self.prev_char();
                TextEdit::Moved
            }
            (KeyCode::Right, 0) | (KeyCode::Char('f'), CTRL) => {
                self.cursor = self.next_char();
                TextEdit::Moved
            }
            (KeyCode::Left, CTRL) | (KeyCode::Left, ALT) | (KeyCode::Char('b'), ALT) => {
                self.cursor = self.prev_word();
                TextEdit::Moved
            }
            (KeyCode::Right, CTRL) | (KeyCode::Right, ALT) | (KeyCode::Char('f'), ALT) => {
                self.cursor = self.next_word();
                TextEdit::Moved
            }
            (KeyCode::Home, 0) | (KeyCode::Char('a'), CTRL) => {
                self.cursor = 0;
                TextEdit::Moved
            }
            (KeyCode::End, 0) | (KeyCode::Char('e'), CTRL) => {
                self.cursor = self.text.len();
                TextEdit::Moved
            }
            (KeyCode::Char('u'), CTRL) => {
                if self.cursor > 0 {
                    self.text.drain(..self.cursor);
                    self.cursor = 0;
                }
                TextEdit::Changed
            }
            (KeyCode::Char('k'), CTRL) => {
                self.text.truncate(self.cursor);
                TextEdit::Changed
            }
            (KeyCode::Char('w'), CTRL) | (KeyCode::Backspace, ALT) | (KeyCode::Backspace, CTRL) => {
                let cut = self.prev_word();
                if cut < self.cursor {
                    self.text.drain(cut..self.cursor);
                    self.cursor = cut;
                }
                TextEdit::Changed
            }
            (KeyCode::Delete, CTRL) | (KeyCode::Delete, ALT) | (KeyCode::Char('d'), ALT) => {
                let end = self.next_word();
                if end > self.cursor {
                    self.text.drain(self.cursor..end);
                }
                TextEdit::Changed
            }
            _ => TextEdit::Ignored,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PromptKind {
    RenameWindow,
    RenameSession(SessionId),
    NewSession,
    Search { pane: PaneId, forward: bool },
}

pub struct Prompt {
    pub title: String,
    pub input: TextInput,
    pub kind: PromptKind,
}

impl Prompt {
    pub fn new(title: impl Into<String>, text: impl Into<String>, kind: PromptKind) -> Self {
        Self { title: title.into(), input: TextInput::from_text(text), kind }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kill {
    Pane(PaneId),
    Window(SessionId, WindowId),
    Session(SessionId),
}

pub struct Confirm {
    pub text: String,
    pub then: Kill,
}

/// Labels match fuzzily; the detail column (paths, key names) only matches
/// literally, or a long path would match almost any query by accident.
fn item_score(query: &str, item: &PickItem) -> Option<i32> {
    let detail = item.detail.to_lowercase();
    let mut total = 0;
    for term in query.to_lowercase().split_whitespace() {
        match fuzzy_score(term, &item.label) {
            Some(s) => total += s,
            None if detail.contains(term) => total += 5,
            None => return None,
        }
    }
    Some(total)
}

/// Score `text` against a query of space-separated terms, each of which must
/// appear as a subsequence. Higher is better; `None` means no match.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let mut total = 0;
    for term in query.to_lowercase().split_whitespace() {
        total += term_score(&term.chars().collect::<Vec<_>>(), &text)?;
    }
    Some(total)
}

fn term_score(term: &[char], text: &[char]) -> Option<i32> {
    // Try every starting position of the first character and keep the best
    // greedy match; cheap for the short strings a picker holds.
    let first = *term.first()?;
    let mut best: Option<i32> = None;
    for start in (0..text.len()).filter(|i| text[*i] == first) {
        let mut score = 0;
        let mut pos = start;
        let mut prev: Option<usize> = None;
        let mut ok = true;
        for (n, c) in term.iter().enumerate() {
            let found = if n == 0 { Some(start) } else { (pos..text.len()).find(|i| text[*i] == *c) };
            let Some(i) = found else {
                ok = false;
                break;
            };
            score += 10;
            if prev.is_some_and(|p| p + 1 == i) {
                score += 15;
            } else if let Some(p) = prev {
                score -= ((i - p) as i32).min(8);
            }
            if i == 0 || !text[i - 1].is_alphanumeric() {
                score += 12;
            }
            prev = Some(i);
            pos = i + 1;
        }
        if ok {
            score -= (start as i32).min(10) / 2;
            best = Some(best.map_or(score, |b: i32| b.max(score)));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matching() {
        assert!(fuzzy_score("spr", "split-right").is_some());
        assert!(fuzzy_score("xyz", "split-right").is_none());
        assert!(fuzzy_score("", "anything").is_some());
        // Contiguous and word-start matches rank higher.
        let exact = fuzzy_score("split", "split right").unwrap();
        let spread = fuzzy_score("split", "swap pane left in tab").unwrap();
        assert!(exact > spread, "{exact} vs {spread}");
        let word = fuzzy_score("new", "new window").unwrap();
        let inner = fuzzy_score("new", "renew lease").unwrap();
        assert!(word > inner);
        // All terms must match, in any order.
        assert!(fuzzy_score("win new", "new window").is_some());
        assert!(fuzzy_score("win zzz", "new window").is_none());
        assert!(fuzzy_score("NEW", "new window").is_some());
    }

    #[test]
    fn picker_filtering() {
        let item = |label: &str| PickItem {
            label: label.to_string(),
            detail: String::new(),
            indent: 0,
            current: label == "beta",
            target: Target::Session(0),
        };
        let mut p = Picker::new("t", vec![item("alpha"), item("beta"), item("gamma")]);
        assert_eq!(p.current().unwrap().label, "beta");
        p.move_by(1);
        assert_eq!(p.current().unwrap().label, "gamma");
        p.move_by(1);
        assert_eq!(p.current().unwrap().label, "alpha");
        p.query = TextInput::from_text("mm");
        p.refilter();
        assert_eq!(p.shown.len(), 1);
        assert_eq!(p.current().unwrap().label, "gamma");
        p.query = TextInput::from_text("zzz");
        p.refilter();
        assert!(p.current().is_none());
        p.move_by(1);

        // Details match as plain substrings only, and rank below labels.
        let with = |label: &str, detail: &str| PickItem {
            label: label.to_string(),
            detail: detail.to_string(),
            indent: 0,
            current: false,
            target: Target::Session(0),
        };
        let mut p = Picker::new(
            "t",
            vec![with("1: bash", "/srv/top/secret"), with("2: top", "/home"), with("3: vim", "/t/o/p")],
        );
        p.query = TextInput::from_text("top");
        p.refilter();
        let labels: Vec<&str> = p.shown.iter().map(|i| p.items[*i].label.as_str()).collect();
        assert_eq!(labels, ["2: top", "1: bash"]);
    }

    #[test]
    fn text_editing_and_cursor_navigation() {
        let mut input = TextInput::from_text("hello big world");
        assert_eq!(input.cursor, input.text.len());
        assert_eq!(input.handle_key(Key::ctrl('w')), TextEdit::Changed);
        assert_eq!(input.as_str(), "hello big ");
        assert_eq!(input.handle_key(Key::ctrl('w')), TextEdit::Changed);
        assert_eq!(input.as_str(), "hello ");
        assert_eq!(input.handle_key(Key::ch('x')), TextEdit::Changed);
        assert_eq!(input.handle_key(Key::plain(KeyCode::Backspace)), TextEdit::Changed);
        assert_eq!(input.as_str(), "hello ");
        assert_eq!(input.handle_key(Key::plain(KeyCode::Left)), TextEdit::Moved);
        assert_eq!(input.handle_key(Key::plain(KeyCode::Left)), TextEdit::Moved);
        assert_eq!(input.handle_key(Key::ch('!')), TextEdit::Changed);
        assert_eq!(input.as_str(), "hell!o ");
        assert_eq!(input.handle_key(Key::plain(KeyCode::Delete)), TextEdit::Changed);
        assert_eq!(input.as_str(), "hell! ");
        assert_eq!(input.handle_key(Key::plain(KeyCode::Home)), TextEdit::Moved);
        assert_eq!(input.handle_key(Key::ch('>')), TextEdit::Changed);
        assert_eq!(input.as_str(), ">hell! ");
        assert_eq!(input.handle_key(Key::plain(KeyCode::End)), TextEdit::Moved);
        assert_eq!(input.handle_key(Key::ch('<')), TextEdit::Changed);
        assert_eq!(input.as_str(), ">hell! <");
        assert_eq!(input.handle_key(Key::new(KeyCode::Left, CTRL)), TextEdit::Moved);
        assert_eq!(input.handle_key(Key::ctrl('k')), TextEdit::Changed);
        assert_eq!(input.as_str(), ">hell! ");
        assert_eq!(input.handle_key(Key::ctrl('u')), TextEdit::Changed);
        assert_eq!(input.as_str(), "");
        assert_eq!(input.handle_key(Key::plain(KeyCode::Up)), TextEdit::Ignored);

        // Multi-byte UTF-8 cursor navigation stays on character boundaries.
        let mut utf8 = TextInput::from_text("café");
        assert_eq!(utf8.handle_key(Key::plain(KeyCode::Left)), TextEdit::Moved);
        assert_eq!(utf8.handle_key(Key::ch('!')), TextEdit::Changed);
        assert_eq!(utf8.as_str(), "caf!é");
        assert_eq!(utf8.handle_key(Key::plain(KeyCode::Right)), TextEdit::Moved);
        assert_eq!(utf8.handle_key(Key::ch('?')), TextEdit::Changed);
        assert_eq!(utf8.as_str(), "caf!é?");
    }
}
