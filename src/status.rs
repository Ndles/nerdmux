//! Status requests (DECRQSS, `ESC P $ q … ESC \`) that the terminal engine
//! does not answer. Programs use the one for text attributes to learn what
//! the terminal supports: nvim sets a curly underline, asks, and draws curly
//! underlines only if the answer still has it.

use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::Color;
use std::fmt::Write;

/// Finds status requests in a program's output, which may arrive split
/// across reads.
#[derive(Default)]
pub struct Scanner {
    state: State,
    request: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Text,
    Esc,
    /// `ESC P`
    Dcs,
    /// `ESC P $`
    Dollar,
    /// `ESC P $ q`, collecting the request.
    Request,
    /// `ESC` inside the request: the start of the terminator.
    RequestEsc,
}

impl Scanner {
    /// Look at one more byte; returns the request when this byte ends one.
    pub fn push(&mut self, b: u8) -> Option<Vec<u8>> {
        const ESC: u8 = 0x1b;
        self.state = match (self.state, b) {
            (State::Request, ESC) => State::RequestEsc,
            (State::RequestEsc, b'\\') => {
                self.state = State::Text;
                return Some(std::mem::take(&mut self.request));
            }
            (_, ESC) => State::Esc,
            (State::Esc, b'P') | (State::RequestEsc, b'P') => State::Dcs,
            (State::Dcs, b'$') => State::Dollar,
            (State::Dollar, b'q') => {
                self.request.clear();
                State::Request
            }
            // Requests are a few characters; anything else is not one.
            (State::Request, 0x20..=0x7e) if self.request.len() < 8 => {
                self.request.push(b);
                State::Request
            }
            _ => State::Text,
        };
        None
    }
}

/// Program / agent lifecycle state reported via OSC 7501 (Program Status Protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl ProgramStatus {
    /// Higher-priority statuses win when a window has multiple panes.
    pub fn priority(self) -> u8 {
        match self {
            ProgramStatus::Idle => 0,
            ProgramStatus::Done => 1,
            ProgramStatus::Working => 2,
            ProgramStatus::Error => 3,
            ProgramStatus::Blocked => 4,
        }
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, ProgramStatus::Blocked | ProgramStatus::Error)
    }

    pub fn symbol(self) -> &'static str {
        match self {
            ProgramStatus::Idle => "",
            ProgramStatus::Working => " ●",
            ProgramStatus::Blocked => " ?",
            ProgramStatus::Done => " ✓",
            ProgramStatus::Error => " ✗",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            ProgramStatus::Idle => "·",
            ProgramStatus::Working => "●",
            ProgramStatus::Blocked => "?",
            ProgramStatus::Done => "✓",
            ProgramStatus::Error => "✗",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProgramStatus::Idle => "idle",
            ProgramStatus::Working => "working",
            ProgramStatus::Blocked => "waiting",
            ProgramStatus::Done => "done",
            ProgramStatus::Error => "error",
        }
    }

    /// Ordering for the agent overview: panes needing user action first.
    pub fn urgency(self) -> u8 {
        match self {
            ProgramStatus::Idle => 0,
            ProgramStatus::Working => 1,
            ProgramStatus::Done => 2,
            ProgramStatus::Error => 3,
            ProgramStatus::Blocked => 4,
        }
    }

    /// Parse a status name (`working`, `blocked`, `done`, `error`, `idle`, `clear`).
    /// Returns `Some(None)` to clear status, `Some(Some(st))` to set it, or `None` if unknown.
    pub fn parse(s: &str) -> Option<Option<ProgramStatus>> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "clear" | "none" | "reset" => Some(None),
            "idle" => Some(Some(ProgramStatus::Idle)),
            "working" | "running" | "busy" | "active" => Some(Some(ProgramStatus::Working)),
            "blocked" | "waiting" | "input" | "needs_input" | "attention" => Some(Some(ProgramStatus::Blocked)),
            "done" | "completed" | "finished" | "success" => Some(Some(ProgramStatus::Done)),
            "error" | "failed" => Some(Some(ProgramStatus::Error)),
            _ => None,
        }
    }
}

/// XTerm `modifyOtherKeys` mode change or query (`CSI > 4 ; n m`, `CSI ? 4 m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModKeysEvent {
    Set(u8),
    Query,
}

/// Finds xterm `modifyOtherKeys` sequences in a program's output, even when
/// split across reads.
#[derive(Default)]
pub struct ModKeysScanner {
    state: ModKeysState,
    prefix: u8,
    buf: [u8; 8],
    len: usize,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum ModKeysState {
    #[default]
    Text,
    Esc,
    Csi,
    Params,
}

impl ModKeysScanner {
    pub fn push(&mut self, b: u8) -> Option<ModKeysEvent> {
        const ESC: u8 = 0x1b;
        match (self.state, b) {
            (_, ESC) => {
                self.state = ModKeysState::Esc;
                self.len = 0;
            }
            (ModKeysState::Esc, b'[') => {
                self.state = ModKeysState::Csi;
            }
            (ModKeysState::Csi, b'>' | b'?') => {
                self.prefix = b;
                self.len = 0;
                self.state = ModKeysState::Params;
            }
            (ModKeysState::Params, b'0'..=b'9' | b';') if self.len < self.buf.len() => {
                self.buf[self.len] = b;
                self.len += 1;
            }
            (ModKeysState::Params, b'm') => {
                self.state = ModKeysState::Text;
                let params = &self.buf[..self.len];
                return match (self.prefix, params) {
                    (b'>', b"" | b"4" | b"4;0") => Some(ModKeysEvent::Set(0)),
                    (b'>', b"4;1") => Some(ModKeysEvent::Set(1)),
                    (b'>', b"4;2") => Some(ModKeysEvent::Set(2)),
                    (b'?', b"4") => Some(ModKeysEvent::Query),
                    _ => None,
                };
            }
            _ => {
                self.state = ModKeysState::Text;
                self.len = 0;
            }
        }
        None
    }
}

/// Shell-integration & agent OSC events parsed from a pane's output stream:
/// - `OSC 133;A/B/C/D`: semantic prompt / command lifecycle marks
/// - `OSC 7;file://host/path`: current working directory
/// - `OSC 7501;<state>`: Program Status Protocol (idle/working/blocked/done/error)
/// - `OSC 9;4;<state>[;<pct>]`: progress indicator
/// - `OSC 9;<msg>`, `OSC 777;notify;<title>;<body>`, `OSC 99;...;<body>`: notifications
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscEvent {
    PromptStart,
    PromptEnd,
    CommandStart,
    CommandDone(Option<i32>),
    Cwd(std::path::PathBuf),
    ProgramStatus { status: Option<ProgramStatus>, note: Option<String> },
    Progress(Option<u8>),
    Notify { title: Option<String>, body: String },
}

/// Finds `OSC 133` and `OSC 7` sequences in a program's output, even when
/// split across reads. Supports both BEL (`0x07`) and ST (`ESC \`) terminators.
#[derive(Default)]
pub struct OscScanner {
    state: OscState,
    buf: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum OscState {
    #[default]
    Text,
    Esc,
    /// Inside `ESC ] ...`
    Body,
    /// Saw `ESC` inside body, waiting for `\`
    BodyEsc,
}

/// Cap on OSC payload length we inspect (CWD paths and 133 marks are short).
const MAX_OSC_BYTES: usize = 4096;

impl OscScanner {
    pub fn push(&mut self, b: u8) -> Option<OscEvent> {
        const ESC: u8 = 0x1b;
        const BEL: u8 = 0x07;
        match (self.state, b) {
            (OscState::Body, BEL) => {
                self.state = OscState::Text;
                let data = std::mem::take(&mut self.buf);
                return parse_osc(&data);
            }
            (OscState::Body, ESC) => {
                self.state = OscState::BodyEsc;
            }
            (OscState::BodyEsc, b'\\') => {
                self.state = OscState::Text;
                let data = std::mem::take(&mut self.buf);
                return parse_osc(&data);
            }
            (OscState::BodyEsc, b']') => {
                self.buf.clear();
                self.state = OscState::Body;
            }
            (OscState::BodyEsc, ESC) => {
                self.buf.clear();
                self.state = OscState::Esc;
            }
            (OscState::BodyEsc, _) => {
                self.buf.clear();
                self.state = OscState::Text;
            }
            (_, ESC) => {
                self.buf.clear();
                self.state = OscState::Esc;
            }
            (OscState::Esc, b']') => {
                self.buf.clear();
                self.state = OscState::Body;
            }
            (OscState::Body, byte) => {
                if self.buf.len() < MAX_OSC_BYTES {
                    self.buf.push(byte);
                } else {
                    self.buf.clear();
                    self.state = OscState::Text;
                }
            }
            _ => {
                self.state = OscState::Text;
            }
        }
        None
    }
}

fn parse_osc(data: &[u8]) -> Option<OscEvent> {
    let text = std::str::from_utf8(data).ok()?;
    let (code, rest) = text.split_once(';')?;
    match code {
        "133" => {
            let mut parts = rest.split(';');
            match parts.next()? {
                "A" => Some(OscEvent::PromptStart),
                "B" => Some(OscEvent::PromptEnd),
                "C" => Some(OscEvent::CommandStart),
                "D" => Some(OscEvent::CommandDone(parts.next().and_then(|s| s.parse().ok()))),
                _ => None,
            }
        }
        "7" => parse_osc7_cwd(rest).map(OscEvent::Cwd),
        "7501" => parse_osc7501(rest),
        "9" => parse_osc9(rest),
        "777" => parse_osc777(rest),
        "99" => parse_osc99(rest),
        _ => None,
    }
}

fn parse_osc7501(rest: &str) -> Option<OscEvent> {
    // Supports both simple `OSC 7501;working` and key=value forms like `OSC 7501;state=blocked;msg=Needs approval`.
    let mut parts = rest.split(';');
    let first = parts.next()?.trim();
    let state = first.strip_prefix("state=").unwrap_or(first);
    let status = ProgramStatus::parse(state)?;
    let mut note = None;
    for part in parts {
        if let Some(val) = part.trim().strip_prefix("msg=").or_else(|| part.trim().strip_prefix("note=")) {
            let clean = sanitize_notify(val);
            if !clean.is_empty() {
                note = Some(clean);
            }
        }
    }
    Some(OscEvent::ProgramStatus { status, note })
}

fn parse_osc9(rest: &str) -> Option<OscEvent> {
    if let Some(prog) = rest.strip_prefix("4;") {
        let mut parts = prog.split(';');
        let state = parts.next()?.trim();
        let pct = parts.next().and_then(|p| p.trim().parse::<u8>().ok()).map(|n| n.min(100));
        return match state {
            "0" => Some(OscEvent::Progress(None)),
            "1" | "2" | "4" => Some(OscEvent::Progress(Some(pct.unwrap_or(0)))),
            "3" => Some(OscEvent::ProgramStatus { status: Some(ProgramStatus::Working), note: None }),
            _ => None,
        };
    }
    let body = sanitize_notify(rest);
    (!body.is_empty()).then_some(OscEvent::Notify { title: None, body })
}

fn parse_osc777(rest: &str) -> Option<OscEvent> {
    let payload = rest.strip_prefix("notify;")?;
    let (title, body) = payload.split_once(';')?;
    let title = sanitize_notify(title);
    let body = sanitize_notify(body);
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(OscEvent::Notify { title: (!title.is_empty()).then_some(title), body })
}

fn parse_osc99(rest: &str) -> Option<OscEvent> {
    let (_, body) = rest.split_once(';')?;
    let body = sanitize_notify(body);
    (!body.is_empty()).then_some(OscEvent::Notify { title: None, body })
}

fn sanitize_notify(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect::<String>().trim().to_string()
}

fn parse_osc7_cwd(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_start = rest.find('/')?;
    let raw = &rest[path_start..];
    let decoded = percent_decode(raw);
    (!decoded.is_empty()).then(|| std::path::PathBuf::from(decoded))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The answer to `request`, given the attributes text is written with now.
pub fn reply(request: &[u8], template: &Cell) -> Vec<u8> {
    match request {
        b"m" => format!("\x1bP1$r{}m\x1b\\", sgr(template)).into_bytes(),
        // Valid replies for other settings are not offered.
        _ => b"\x1bP0$r\x1b\\".to_vec(),
    }
}

/// The SGR parameters that produce `cell`'s attributes from a reset.
pub fn sgr(cell: &Cell) -> String {
    let mut out = String::from("0");
    let flags = cell.flags;
    let simple = [(Flags::BOLD, "1"), (Flags::DIM, "2"), (Flags::ITALIC, "3")];
    for (flag, code) in simple {
        if flags.contains(flag) {
            out.push(';');
            out.push_str(code);
        }
    }
    let underline = [
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
    ];
    if let Some((_, code)) = underline.iter().find(|(flag, _)| flags.contains(*flag)) {
        out.push(';');
        out.push_str(code);
    }
    let more = [(Flags::INVERSE, "7"), (Flags::HIDDEN, "8"), (Flags::STRIKEOUT, "9")];
    for (flag, code) in more {
        if flags.contains(flag) {
            out.push(';');
            out.push_str(code);
        }
    }
    color(&mut out, cell.fg, 30, 38);
    color(&mut out, cell.bg, 40, 48);
    if let Some(c) = cell.underline_color() {
        color(&mut out, c, 0, 58);
    }
    out
}

/// Append `c` as `;<base + n>` for the 16 named colors (`;<extended>:5:n`
/// when there is no base), or in the extended forms. Default colors add
/// nothing.
fn color(out: &mut String, c: Color, base: u16, extended: u16) {
    let _ = match c {
        Color::Named(n) if (n as usize) < 8 && base != 0 => write!(out, ";{}", base + n as u16),
        Color::Named(n) if (n as usize) < 16 && base != 0 => write!(out, ";{}", base + 60 + n as u16 - 8),
        Color::Named(n) if (n as usize) < 16 => write!(out, ";{extended}:5:{}", n as usize),
        Color::Named(_) => Ok(()),
        Color::Indexed(i) => write!(out, ";{extended}:5:{i}"),
        Color::Spec(rgb) => write!(out, ";{extended}:2::{}:{}:{}", rgb.r, rgb.g, rgb.b),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::vte::ansi::{NamedColor, Rgb};

    fn scan(scanner: &mut Scanner, bytes: &[u8]) -> Vec<Vec<u8>> {
        bytes.iter().filter_map(|b| scanner.push(*b)).collect()
    }

    #[test]
    fn finds_requests_even_when_split() {
        let mut s = Scanner::default();
        assert_eq!(scan(&mut s, b"text\x1b[4:3m\x1bP$qm\x1b\\\x1b[c"), vec![b"m".to_vec()]);
        assert!(scan(&mut s, b"\x1bP$").is_empty());
        assert!(scan(&mut s, b"q\"p\x1b").is_empty());
        assert_eq!(scan(&mut s, b"\\"), vec![b"\"p".to_vec()]);
        // Other DCS strings and broken requests are not answered.
        assert!(scan(&mut s, b"\x1bP=1s\x1b\\\x1bP$q\nm\x1b\\\x1bP$qtoolongrequest\x1b\\").is_empty());
    }

    #[test]
    fn reports_the_current_attributes() {
        let mut cell = Cell::default();
        assert_eq!(reply(b"m", &cell), b"\x1bP1$r0m\x1b\\");
        cell.flags = Flags::BOLD | Flags::UNDERCURL | Flags::INVERSE;
        cell.fg = Color::Named(NamedColor::BrightRed);
        cell.bg = Color::Indexed(236);
        cell.set_underline_color(Some(Color::Spec(Rgb { r: 255, g: 0, b: 0 })));
        assert_eq!(reply(b"m", &cell), b"\x1bP1$r0;1;4:3;7;91;48:5:236;58:2::255:0:0m\x1b\\");
        assert_eq!(reply(b"\"p", &cell), b"\x1bP0$r\x1b\\");
    }

    #[test]
    fn parses_osc_133_and_osc_7_even_when_split() {
        let mut s = OscScanner::default();
        let mut feed = |bytes: &[u8]| bytes.iter().filter_map(|b| s.push(*b)).collect::<Vec<_>>();
        assert_eq!(feed(b"hi\x1b]133;A\x07\x1b]133;B\x1b\\"), vec![OscEvent::PromptStart, OscEvent::PromptEnd]);
        assert!(feed(b"\x1b]133;D;").is_empty());
        assert_eq!(feed(b"42\x07"), vec![OscEvent::CommandDone(Some(42))]);
        assert_eq!(
            feed(b"\x1b]7;file://myhost/home/pk/my%20repo\x07"),
            vec![OscEvent::Cwd(std::path::PathBuf::from("/home/pk/my repo"))]
        );
        assert_eq!(feed(b"\x1b]133;C\x07"), vec![OscEvent::CommandStart]);
    }

    #[test]
    fn parses_osc_7501_progress_and_notifications() {
        let mut s = OscScanner::default();
        let mut feed = |bytes: &[u8]| bytes.iter().filter_map(|b| s.push(*b)).collect::<Vec<_>>();
        assert_eq!(
            feed(b"\x1b]7501;working\x07"),
            vec![OscEvent::ProgramStatus { status: Some(ProgramStatus::Working), note: None }]
        );
        assert_eq!(
            feed(b"\x1b]7501;state=blocked;msg=Needs approval\x1b\\"),
            vec![OscEvent::ProgramStatus { status: Some(ProgramStatus::Blocked), note: Some("Needs approval".into()) }]
        );
        assert_eq!(
            feed(b"\x1b]7501;done\x07"),
            vec![OscEvent::ProgramStatus { status: Some(ProgramStatus::Done), note: None }]
        );
        assert_eq!(feed(b"\x1b]7501;clear\x07"), vec![OscEvent::ProgramStatus { status: None, note: None }]);
        assert_eq!(feed(b"\x1b]9;4;1;65\x07"), vec![OscEvent::Progress(Some(65))]);
        assert_eq!(feed(b"\x1b]9;4;0\x07"), vec![OscEvent::Progress(None)]);
        assert_eq!(
            feed(b"\x1b]9;build finished\x07"),
            vec![OscEvent::Notify { title: None, body: "build finished".into() }]
        );
        assert_eq!(
            feed(b"\x1b]777;notify;Agent;Needs approval\x07"),
            vec![OscEvent::Notify { title: Some("Agent".into()), body: "Needs approval".into() }]
        );
        assert_eq!(feed(b"\x1b]99;i=1:d=0;hello\x1b\\"), vec![OscEvent::Notify { title: None, body: "hello".into() }]);
    }

    #[test]
    fn parses_modify_other_keys_even_when_split() {
        let mut s = ModKeysScanner::default();
        let mut feed = |bytes: &[u8]| bytes.iter().filter_map(|b| s.push(*b)).collect::<Vec<_>>();
        assert_eq!(feed(b"text\x1b[38;5;1m\x1b[>4;2m"), vec![ModKeysEvent::Set(2)]);
        assert!(feed(b"\x1b[>4;").is_empty());
        assert_eq!(feed(b"1m"), vec![ModKeysEvent::Set(1)]);
        assert_eq!(feed(b"\x1b[?4m"), vec![ModKeysEvent::Query]);
        assert_eq!(feed(b"\x1b[>4;0m\x1b[>4m\x1b[>m"), vec![ModKeysEvent::Set(0); 3]);
        assert!(feed(b"\x1b[>0;2m\x1b[?2m").is_empty());
    }
}
