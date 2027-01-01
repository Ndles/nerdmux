//! A pane: one pseudo-terminal, the program running in it, and the
//! emulated screen (with scrollback) that program draws on.

use crate::input;
use crate::layout::PaneId;
use crate::procinfo;
use crate::proto::{Key, Mouse};
use crate::status;
use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction as GridDir, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{self, Config as TermConfig, Term, TermMode};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle, Processor};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Collects the events the emulator raises while parsing output.
#[derive(Clone)]
pub struct Listener(Arc<Mutex<Vec<TermEvent>>>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(_)
            | TermEvent::Title(_)
            | TermEvent::ResetTitle
            | TermEvent::Bell
            | TermEvent::ClipboardStore(..)
            | TermEvent::TextAreaSizeRequest(_) => {
                if let Ok(mut q) = self.0.lock() {
                    q.push(event);
                }
            }
            _ => {}
        }
    }
}

struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// What a pane's threads report: output to feed, and the end of the
/// program. Whoever owns the pane turns these into events of its own
/// through `From`.
#[derive(Debug)]
pub enum PaneEvent {
    Output(PaneId, Vec<u8>),
    Eof(PaneId),
    Exit(PaneId),
}

/// Things the server has to react to after a pane processed output.
#[derive(Debug, PartialEq)]
pub enum Notice {
    Bell,
    Clipboard(String),
}

pub struct CopyMode {
    pub search: Option<RegexSearch>,
    pub query: String,
    pub forward: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorInfo {
    pub col: u16,
    pub row: u16,
    /// Parameter for DECSCUSR (`CSI n SP q`); 0 is the terminal's default.
    pub style: u8,
}

pub struct SpawnOpts<'a> {
    pub cols: u16,
    pub rows: u16,
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: &'a [(String, String)],
    pub term: &'a str,
    pub scrollback: usize,
    /// The nerdmux server's socket, so programs in the pane can find it;
    /// `None` for a pane that does not live in a nerdmux server.
    pub socket: Option<&'a str>,
}

pub struct Pane {
    pub term: Term<Listener>,
    parser: Processor,
    /// Spots the status requests the emulator leaves unanswered.
    status: status::Scanner,
    /// Spots xterm `modifyOtherKeys` sequences the emulator ignores.
    mod_keys_scanner: status::ModKeysScanner,
    /// Active xterm `modifyOtherKeys` level (0..=2) per screen (main / alternate).
    modify_other_keys: [u8; 2],
    /// Spots OSC 133 (prompt marks) and OSC 7 (working directory).
    osc: status::OscScanner,
    events: Arc<Mutex<Vec<TermEvent>>>,
    master: Box<dyn MasterPty + Send>,
    writer: SyncSender<Vec<u8>>,
    pub pid: Option<u32>,
    /// Set once the child has been reaped, so its pid is never signalled again.
    reaped: Arc<AtomicBool>,
    /// The child's exit code, once it has been reaped.
    exit_code: Arc<Mutex<Option<u32>>>,
    /// Title set by the program through OSC 0/2.
    pub title: String,
    /// Process group that set `title`; the title is dropped once another
    /// one takes the foreground.
    title_owner: Option<i32>,
    /// The pane runs a shell, whose own titles are ignored: shells set one
    /// at every prompt ("user@host: dir"), and the program name says more.
    shell: bool,
    /// Name of the foreground program, refreshed periodically.
    pub name: String,
    /// Working directory of the foreground program and the git branch
    /// there, refreshed along with `name`.
    pub place: Option<(PathBuf, Option<String>)>,
    pub cols: u16,
    pub rows: u16,
    pub copy: Option<CopyMode>,
    pub last_focus: u64,
    spawned: Instant,
    /// The program printed something since the snapshot last took its text.
    pub printed: bool,
    /// Someone typed or pasted into the pane.
    pub touched: bool,
    /// Stable ID for this pane's persistent shell command history file.
    pub history_id: Option<String>,
    /// Working directory reported by the shell via OSC 7 (works even over SSH).
    pub osc_cwd: Option<PathBuf>,
    /// Whether the shell has signalled its prompt is ready via OSC 133;B.
    pub prompt_ready: bool,
    /// Last command exit code reported via OSC 133;D.
    pub last_exit_code: Option<i32>,
    /// Agent/program status reported via OSC 7501, `nerdmux status`, or passive agent detection.
    pub program_status: Option<status::ProgramStatus>,
    /// True when `program_status` came from explicit OSC 7501 / `nerdmux status`.
    pub status_explicit: bool,
    /// Optional short status message (from `nerdmux status -m`, OSC 7501 `msg=`, or notification).
    pub status_note: Option<String>,
    /// When `program_status` (or agent detection) last changed, for elapsed time display.
    pub status_since: Option<Instant>,
    /// Detected AI CLI agent name (e.g. "claude", "agy") when foreground process matches `config.agents`.
    pub agent: Option<String>,
    /// Last time this pane produced output bytes (for passive working -> done detection).
    last_output_at: Option<Instant>,
    /// Start of the current continuous output burst.
    burst_started_at: Option<Instant>,
    /// Cumulative bytes seen in the current output burst.
    burst_bytes: usize,
    /// Last time the user typed or pasted into this pane.
    last_input_at: Option<Instant>,
    /// Progress percentage (0..=100) reported via OSC 9;4.
    pub progress: Option<u8>,
    /// Pane needs user attention (OSC 7501 blocked/error or notification while unfocused).
    pub attention: bool,
    /// Latest desktop notification emitted by this pane, waiting for the server to forward.
    pub pending_notify: Option<(Option<String>, String)>,
    /// Grid line numbers of OSC 133;A prompts (shifted as scrollback grows).
    prompt_lines: Vec<i32>,
    /// Grid line where the current command's output began (OSC 133;C).
    cmd_start_line: Option<i32>,
    /// Last recorded `grid().history_size()` to shift line markers on scroll.
    last_history_size: usize,
    /// Captured output of the last completed command (OSC 133;C → OSC 133;D).
    pub last_output: String,
}

/// Marker for "the program never chose a cursor shape": DECSCUSR cannot
/// select a hollow block, so seeing one means the default is still active.
const UNSET_CURSOR: CursorShape = CursorShape::HollowBlock;

impl Pane {
    pub fn spawn<E: From<PaneEvent> + Send + 'static>(
        id: PaneId,
        opts: SpawnOpts,
        tx: SyncSender<E>,
    ) -> anyhow::Result<Pane> {
        if opts.command.is_empty() {
            anyhow::bail!("empty command");
        }
        let cols = opts.cols.max(2);
        let rows = opts.rows.max(1);
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;

        let mut cmd = CommandBuilder::new(&opts.command[0]);
        cmd.args(&opts.command[1..]);
        cmd.env_clear();
        for (k, v) in opts.env {
            cmd.env(k, v);
        }
        for k in ["COLUMNS", "LINES", "TERMCAP", "TMUX", "TMUX_PANE", "STY", "WINDOWID", "TERM_SESSION_ID"] {
            cmd.env_remove(k);
        }
        // The outer terminal's identity: left in, shells load its integration
        // (VTE's sets the title and prompt marks) and its tools reach past us.
        for k in OUTER_TERMINAL_VARS {
            cmd.env_remove(k);
        }
        cmd.env("TERM", opts.term);
        cmd.env("TERM_PROGRAM", "nerdmux");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        if let Some(socket) = opts.socket {
            cmd.env("NERDMUX", socket);
            cmd.env("NERDMUX_PANE", id.to_string());
        }
        if let Some(cwd) = opts.cwd.filter(|p| p.is_dir()) {
            cmd.cwd(cwd);
        }

        let mut child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let pid = child.process_id();
        let name = base_name(&opts.command[0]);
        let shell = SHELLS.contains(&name.as_str());

        let mut reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let mut pty_writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        // Writes go through a bounded queue + thread so a program that stops
        // reading its input can never stall or OOM the server.
        let (writer, writer_rx) = mpsc::sync_channel::<Vec<u8>>(256);
        if let Err(e) = thread::Builder::new().name(format!("pane-{id}-write")).spawn(move || {
            for data in writer_rx {
                if pty_writer.write_all(&data).is_err() {
                    break;
                }
                let _ = pty_writer.flush();
            }
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }

        let reader_tx = tx.clone();
        if let Err(e) = thread::Builder::new().name(format!("pane-{id}-read")).spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if reader_tx.send(PaneEvent::Output(id, buf[..n].to_vec()).into()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = reader_tx.send(PaneEvent::Eof(id).into());
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }

        let reaped = Arc::new(AtomicBool::new(false));
        let reaped_flag = reaped.clone();
        let exit_code = Arc::new(Mutex::new(None));
        let exit_slot = exit_code.clone();
        if let Err(e) = thread::Builder::new().name(format!("pane-{id}-wait")).spawn(move || {
            let status = child.wait();
            if let (Ok(status), Ok(mut slot)) = (status, exit_slot.lock()) {
                *slot = Some(status.exit_code());
            }
            reaped_flag.store(true, Ordering::SeqCst);
            let _ = tx.send(PaneEvent::Exit(id).into());
        }) {
            if let Some(p) = pid.map(|p| p as i32).filter(|p| *p > 1) {
                // SAFETY: plain signal delivery to a child we spawned.
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
            }
            return Err(e.into());
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let config = TermConfig {
            scrolling_history: opts.scrollback,
            default_cursor_style: CursorStyle { shape: UNSET_CURSOR, blinking: false },
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        let size = TermSize { cols: cols as usize, rows: rows as usize };
        let term = Term::new(config, &size, Listener(events.clone()));

        Ok(Pane {
            term,
            parser: Processor::new(),
            status: status::Scanner::default(),
            mod_keys_scanner: status::ModKeysScanner::default(),
            modify_other_keys: [0; 2],
            osc: status::OscScanner::default(),
            events,
            master: pair.master,
            writer,
            pid,
            reaped,
            exit_code,
            title: String::new(),
            title_owner: None,
            shell,
            name,
            place: None,
            cols,
            rows,
            copy: None,
            last_focus: 0,
            spawned: Instant::now(),
            printed: false,
            touched: false,
            history_id: None,
            osc_cwd: None,
            prompt_ready: false,
            last_exit_code: None,
            program_status: None,
            status_explicit: false,
            status_note: None,
            status_since: None,
            agent: None,
            last_output_at: None,
            burst_started_at: None,
            burst_bytes: 0,
            last_input_at: None,
            progress: None,
            attention: false,
            pending_notify: None,
            prompt_lines: Vec::new(),
            cmd_start_line: None,
            last_history_size: 0,
            last_output: String::new(),
        })
    }

    fn sync_scroll_marks(&mut self) {
        let hist = self.term.grid().history_size();
        if hist > self.last_history_size {
            let delta = (hist - self.last_history_size) as i32;
            let top = self.term.topmost_line().0;
            for line in &mut self.prompt_lines {
                *line -= delta;
            }
            self.prompt_lines.retain(|&l| l >= top);
            if let Some(ref mut start) = self.cmd_start_line {
                *start = (*start - delta).max(top);
            }
        }
        self.last_history_size = hist;
    }

    /// Feed program output into the emulator.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Notice> {
        self.printed = true;
        let mut notices = Vec::new();
        let mut start = 0;
        for (i, b) in bytes.iter().enumerate() {
            if let Some(ev) = self.osc.push(*b) {
                match ev {
                    status::OscEvent::PromptStart => {
                        self.parser.advance(&mut self.term, &bytes[start..=i]);
                        start = i + 1;
                        self.sync_scroll_marks();
                        let line = self.term.grid().cursor.point.line.0;
                        if self.prompt_lines.last().copied() != Some(line) {
                            self.prompt_lines.push(line);
                            if self.prompt_lines.len() > 500 {
                                self.prompt_lines.remove(0);
                            }
                        }
                    }
                    status::OscEvent::PromptEnd => self.prompt_ready = true,
                    status::OscEvent::CommandStart => {
                        self.parser.advance(&mut self.term, &bytes[start..=i]);
                        start = i + 1;
                        self.sync_scroll_marks();
                        self.prompt_ready = false;
                        self.cmd_start_line = Some(self.term.grid().cursor.point.line.0);
                        if self.program_status.is_some_and(|s| !matches!(s, status::ProgramStatus::Working)) {
                            self.program_status = None;
                        }
                        self.progress = None;
                    }
                    status::OscEvent::CommandDone(code) => {
                        self.parser.advance(&mut self.term, &bytes[start..=i]);
                        start = i + 1;
                        self.sync_scroll_marks();
                        self.last_exit_code = code;
                        if let Some(cmd_start) = self.cmd_start_line.take() {
                            let cursor = self.term.grid().cursor.point.line.0;
                            let end_line = (cursor - 1).max(cmd_start);
                            let p_start = Point::new(Line(cmd_start), Column(0));
                            let p_end = Point::new(Line(end_line), self.term.last_column());
                            let captured = self.term.bounds_to_string(p_start, p_end);
                            let trimmed = captured.trim();
                            if !trimmed.is_empty() {
                                self.last_output = trimmed.to_string();
                            }
                        }
                    }
                    status::OscEvent::Cwd(path) => self.osc_cwd = Some(path),
                    status::OscEvent::ProgramStatus { status: st, note } => {
                        self.set_status(st, note, true);
                    }
                    status::OscEvent::Progress(pct) => self.progress = pct,
                    status::OscEvent::Notify { title, body } => {
                        self.pending_notify = Some((title, body));
                    }
                }
            }
            if let Some(ev) = self.mod_keys_scanner.push(*b) {
                self.parser.advance(&mut self.term, &bytes[start..=i]);
                start = i + 1;
                self.sync_scroll_marks();
                notices.extend(self.drain_events());
                let slot = usize::from(self.mode().contains(TermMode::ALT_SCREEN));
                match ev {
                    status::ModKeysEvent::Set(level) => self.modify_other_keys[slot] = level,
                    status::ModKeysEvent::Query => {
                        let level = self.modify_other_keys[slot];
                        self.write(format!("\x1b[>4;{level}m").into_bytes());
                    }
                }
            }
            if let Some(request) = self.status.push(*b) {
                // Answer with the state right after the request, and after
                // whatever the emulator owes for the output before it, so
                // replies keep their order.
                self.parser.advance(&mut self.term, &bytes[start..=i]);
                start = i + 1;
                self.sync_scroll_marks();
                notices.extend(self.drain_events());
                self.write(status::reply(&request, &self.term.grid().cursor.template));
            }
        }
        self.parser.advance(&mut self.term, &bytes[start..]);
        self.sync_scroll_marks();
        if !bytes.is_empty() {
            let now = Instant::now();
            if self.agent.is_some() && !self.status_explicit {
                let quiet_since_input =
                    self.last_input_at.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(300));
                if quiet_since_input {
                    let continuing =
                        self.last_output_at.is_some_and(|t| now.duration_since(t) <= Duration::from_millis(2500));
                    if continuing {
                        self.burst_bytes = self.burst_bytes.saturating_add(bytes.len());
                    } else {
                        self.burst_started_at = Some(now);
                        self.burst_bytes = bytes.len();
                    }
                    let sustained = self.burst_bytes >= 256
                        || self.burst_started_at.is_some_and(|s| now.duration_since(s) >= Duration::from_millis(1500));
                    if sustained && self.program_status != Some(status::ProgramStatus::Working) {
                        self.set_status(Some(status::ProgramStatus::Working), None, false);
                    }
                }
            }
            self.last_output_at = Some(now);
        }
        notices.extend(self.drain_events());
        notices
    }

    /// Update this pane's program/agent status. Explicit updates (OSC 7501 or
    /// `nerdmux status`) override passive activity detection until cleared or
    /// the agent exits.
    pub fn set_status(&mut self, st: Option<status::ProgramStatus>, note: Option<String>, explicit: bool) {
        if self.program_status != st {
            self.status_since = st.map(|_| Instant::now());
        } else if self.status_since.is_none() && st.is_some() {
            self.status_since = Some(Instant::now());
        }
        self.program_status = st;
        self.status_explicit = explicit && st.is_some();
        match (st, note) {
            (_, Some(n)) if !n.is_empty() => self.status_note = Some(n),
            (None | Some(status::ProgramStatus::Idle), _) => self.status_note = None,
            (Some(_), None) if explicit => self.status_note = None,
            _ => {}
        }
        if st.is_some_and(status::ProgramStatus::needs_attention) {
            self.attention = true;
        } else if matches!(st, None | Some(status::ProgramStatus::Idle | status::ProgramStatus::Working)) {
            self.attention = false;
        }
    }

    /// Called when the user focuses this pane: clear attention and acknowledge
    /// finished/passively-blocked status.
    pub fn note_focused(&mut self) {
        self.attention = false;
        let clear_to_idle = matches!(self.program_status, Some(status::ProgramStatus::Done))
            || (!self.status_explicit && matches!(self.program_status, Some(status::ProgramStatus::Blocked)));
        if clear_to_idle {
            let next = self.agent.is_some().then_some(status::ProgramStatus::Idle);
            self.set_status(next, None, false);
        }
    }

    /// Periodic passive transition: when an agent stops producing output for 3s,
    /// mark it Done (if unfocused) or Idle (if the user is already watching it).
    pub fn tick_passive_status(&mut self, now: Instant, focused: bool) -> bool {
        if self.agent.is_none() || self.status_explicit || self.program_status != Some(status::ProgramStatus::Working) {
            return false;
        }
        if self.last_output_at.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(3)) {
            let next = if focused { status::ProgramStatus::Idle } else { status::ProgramStatus::Done };
            self.set_status(Some(next), None, false);
            self.burst_started_at = None;
            self.burst_bytes = 0;
            return true;
        }
        false
    }

    /// A program may start a synchronized update and never finish it; the
    /// parser buffers output meanwhile, so flush it once the timeout passes.
    /// Returns `Some(notices)` when a stale sync was flushed.
    pub fn flush_stale_sync(&mut self, now: Instant) -> Option<Vec<Notice>> {
        match self.parser.sync_timeout().sync_timeout() {
            Some(deadline) if now >= deadline => {
                self.parser.stop_sync(&mut self.term);
                Some(self.drain_events())
            }
            _ => None,
        }
    }

    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    fn drain_events(&mut self) -> Vec<Notice> {
        let pending: Vec<TermEvent> = match self.events.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return Vec::new(),
        };
        let mut notices = Vec::new();
        for event in pending {
            match event {
                TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
                TermEvent::Title(t) => {
                    let owner = self.foreground_pid();
                    if self.shell && owner == self.pid.map(|p| p as i32) {
                        self.title.clear();
                    } else {
                        self.title = t;
                        self.title_owner = owner;
                    }
                }
                TermEvent::ResetTitle => self.title.clear(),
                TermEvent::Bell => notices.push(Notice::Bell),
                TermEvent::ClipboardStore(_, text) => notices.push(Notice::Clipboard(text)),
                TermEvent::TextAreaSizeRequest(format) => {
                    let size = WindowSize { num_lines: self.rows, num_cols: self.cols, cell_width: 8, cell_height: 16 };
                    self.write(format(size).into_bytes());
                }
                _ => {}
            }
        }
        notices
    }

    /// Queue raw bytes for the program.
    pub fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.writer.try_send(bytes);
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize { cols: cols as usize, rows: rows as usize });
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn modify_other_keys(&self) -> u8 {
        self.modify_other_keys[usize::from(self.mode().contains(TermMode::ALT_SCREEN))]
    }

    pub fn in_copy_mode(&self) -> bool {
        self.copy.is_some()
    }

    /// Typing snaps the view back to the live screen, like any terminal.
    fn snap_to_bottom(&mut self) {
        if self.term.grid().display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
        self.term.selection = None;
    }

    pub fn send_key(&mut self, key: Key) {
        self.touched = true;
        self.attention = false;
        self.last_input_at = Some(Instant::now());
        self.burst_started_at = None;
        self.burst_bytes = 0;
        if matches!(
            self.program_status,
            Some(status::ProgramStatus::Done | status::ProgramStatus::Blocked | status::ProgramStatus::Error)
        ) && (!self.status_explicit || matches!(self.program_status, Some(status::ProgramStatus::Done)))
        {
            let next = self.agent.is_some().then_some(status::ProgramStatus::Idle);
            self.set_status(next, None, false);
        }
        self.snap_to_bottom();
        let bytes = input::encode_key_with(key, self.mode(), self.modify_other_keys());
        self.write(bytes);
    }

    pub fn send_paste(&mut self, text: &str) {
        self.touched = true;
        self.attention = false;
        self.last_input_at = Some(Instant::now());
        self.burst_started_at = None;
        self.burst_bytes = 0;
        self.snap_to_bottom();
        let bytes = input::encode_paste(text, self.mode());
        self.write(bytes);
    }

    /// Notify the program of focus gain/loss when it enabled mode `?1004`
    /// (used by Neovim `FocusGained` / `autoread`, Helix, etc.).
    pub fn send_focus(&self, focused: bool) {
        if self.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write(if focused { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
        }
    }

    /// Forward a mouse event at pane-local coordinates, if the program wants it.
    pub fn send_mouse(&mut self, m: Mouse, col: u16, row: u16) -> bool {
        match input::encode_mouse(m, col, row, self.mode()) {
            Some(bytes) => {
                self.write(bytes);
                true
            }
            None => false,
        }
    }

    pub fn wants_mouse(&self) -> bool {
        !self.in_copy_mode() && self.mode().intersects(TermMode::MOUSE_MODE)
    }

    // ----- scrollback -----------------------------------------------------

    /// (lines scrolled back, lines of history available)
    pub fn scroll_position(&self) -> (usize, usize) {
        (self.term.grid().display_offset(), self.term.grid().history_size())
    }

    /// Scroll the view; positive is towards older output.
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn clear_history(&mut self) {
        self.term.grid_mut().clear_history();
        self.term.scroll_display(Scroll::Bottom);
        self.prompt_lines.clear();
        self.cmd_start_line = None;
        self.last_history_size = 0;
    }

    /// Jump the copy-mode cursor to the previous OSC 133;A prompt mark.
    pub fn copy_prev_prompt(&mut self) -> bool {
        let cur = self.term.vi_mode_cursor.point.line.0;
        let Some(&line) = self.prompt_lines.iter().rev().find(|&&l| l < cur) else {
            return false;
        };
        self.term.vi_goto_point(Point::new(Line(line), Column(0)));
        true
    }

    /// Jump the copy-mode cursor to the next OSC 133;A prompt mark.
    pub fn copy_next_prompt(&mut self) -> bool {
        let cur = self.term.vi_mode_cursor.point.line.0;
        let Some(&line) = self.prompt_lines.iter().find(|&&l| l > cur) else {
            return false;
        };
        self.term.vi_goto_point(Point::new(Line(line), Column(0)));
        true
    }

    // ----- copy mode ------------------------------------------------------

    pub fn enter_copy(&mut self) {
        if self.copy.is_none() {
            self.term.selection = None;
            if !self.mode().contains(TermMode::VI) {
                self.term.toggle_vi_mode();
            }
            self.copy = Some(CopyMode { search: None, query: String::new(), forward: true });
        }
    }

    pub fn exit_copy(&mut self) {
        if self.copy.take().is_some() {
            self.term.selection = None;
            if self.mode().contains(TermMode::VI) {
                self.term.toggle_vi_mode();
            }
            self.term.scroll_display(Scroll::Bottom);
        }
    }

    pub fn motion(&mut self, motion: ViMotion) {
        self.term.vi_motion(motion);
    }

    /// Move the copy cursor and the view together; positive is up.
    pub fn copy_scroll(&mut self, lines: i32) {
        let cursor = self.term.vi_mode_cursor.scroll(&self.term, lines);
        self.term.vi_mode_cursor = cursor;
        if let Some(sel) = self.term.selection.as_mut() {
            sel.update(cursor.point, Side::Left);
        }
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn copy_goto_top(&mut self) {
        let point = Point::new(self.term.topmost_line(), Column(0));
        self.term.vi_goto_point(point);
    }

    pub fn copy_goto_bottom(&mut self) {
        let point = Point::new(self.term.bottommost_line(), Column(0));
        self.term.vi_goto_point(point);
    }

    pub fn toggle_selection(&mut self, ty: SelectionType) {
        let point = self.term.vi_mode_cursor.point;
        match &mut self.term.selection {
            Some(sel) if sel.ty == ty && !sel.is_empty() => self.term.selection = None,
            Some(sel) if !sel.is_empty() => sel.ty = ty,
            _ => {
                let mut sel = Selection::new(ty, point, Side::Left);
                sel.include_all();
                self.term.selection = Some(sel);
            }
        }
    }

    /// Start selecting at the copy cursor unless a selection already exists.
    pub fn begin_selection(&mut self) {
        if !self.has_selection() {
            let mut sel = Selection::new(SelectionType::Simple, self.term.vi_mode_cursor.point, Side::Left);
            sel.include_all();
            self.term.selection = Some(sel);
        }
    }

    /// Columns and rows.
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// The program's exit code, once it has ended.
    pub fn exit_code(&self) -> Option<u32> {
        self.exit_code.lock().ok().and_then(|code| *code)
    }

    /// The pane's text, scrollback included: all of it, or its last `lines`.
    /// A line the terminal wrapped comes back whole, and the blank rows below
    /// the last output are left out.
    pub fn capture(&self, lines: Option<usize>) -> String {
        let start = Point::new(self.term.topmost_line(), Column(0));
        let end = Point::new(self.term.bottommost_line(), self.term.last_column());
        let text = self.term.bounds_to_string(start, end);
        let text = text.trim_end();
        let Some(lines) = lines else { return text.to_string() };
        let skip = text.lines().count().saturating_sub(lines);
        text.lines().skip(skip).collect::<Vec<_>>().join("\n")
    }

    /// The currently visible lines on screen (respecting `display_offset`).
    pub fn visible_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let cols = grid.columns();
        let rows = self.term.screen_lines();
        let offset = grid.display_offset() as i32;
        let mut out = Vec::with_capacity(rows);
        for y in 0..rows {
            let row = &grid[Line(y as i32 - offset)];
            let mut s = String::with_capacity(cols);
            for x in 0..cols {
                let cell = &row[Column(x)];
                if !cell.flags.contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER) {
                    s.push(if cell.c.is_control() { ' ' } else { cell.c });
                }
            }
            out.push(s);
        }
        out
    }

    /// Select everything, scrollback included.
    pub fn select_all(&mut self) {
        let start = Point::new(self.term.topmost_line(), Column(0));
        let end = Point::new(self.term.bottommost_line(), self.term.last_column());
        self.select_range(SelectionType::Simple, start, end);
    }

    pub fn has_selection(&self) -> bool {
        self.term.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    /// Start a search from the copy cursor. Returns whether anything matched.
    pub fn search(&mut self, query: &str, forward: bool) -> bool {
        let regex = RegexSearch::new(query).or_else(|_| RegexSearch::new(&escape_regex(query)));
        let Some(copy) = self.copy.as_mut() else { return false };
        copy.query = query.to_string();
        copy.forward = forward;
        copy.search = regex.ok();
        self.search_from(false, false)
    }

    pub fn search_next(&mut self, reverse: bool) -> bool {
        self.search_from(reverse, true)
    }

    fn search_from(&mut self, reverse: bool, step: bool) -> bool {
        let Some(copy) = self.copy.as_mut() else { return false };
        let Some(regex) = copy.search.as_mut() else { return false };
        let dir = if copy.forward != reverse { GridDir::Right } else { GridDir::Left };
        let cursor = self.term.vi_mode_cursor.point;
        let origin = if !step {
            cursor
        } else {
            match dir {
                GridDir::Right => cursor.add(&self.term, Boundary::None, 1),
                GridDir::Left => cursor.sub(&self.term, Boundary::None, 1),
            }
        };
        match self.term.search_next(regex, origin, dir, Side::Left, None) {
            Some(found) => {
                self.term.vi_goto_point(*found.start());
                true
            }
            None => false,
        }
    }

    /// Search matches inside the visible part of the screen, for highlighting.
    pub fn visible_matches(&mut self) -> Vec<Match> {
        let Some(regex) = self.copy.as_mut().and_then(|c| c.search.as_mut()) else {
            return Vec::new();
        };
        let offset = self.term.grid().display_offset() as i32;
        let start = Point::new(Line(-offset), Column(0));
        let end = Point::new(Line(self.term.screen_lines() as i32 - 1 - offset), self.term.last_column());
        RegexIter::new(start, end, GridDir::Right, &self.term, regex).take(400).collect()
    }

    // ----- mouse selection ------------------------------------------------

    /// Grid point under a pane-local cell.
    pub fn point_at(&self, col: u16, row: u16) -> Point {
        let col = (col as usize).min(self.term.columns().saturating_sub(1));
        let row = (row as usize).min(self.term.screen_lines().saturating_sub(1));
        term::viewport_to_point(self.term.grid().display_offset(), Point::new(row, Column(col)))
    }

    pub fn select_range(&mut self, ty: SelectionType, start: Point, end: Point) {
        let forward = end >= start;
        let (s_side, e_side) = if forward { (Side::Left, Side::Right) } else { (Side::Right, Side::Left) };
        let mut sel = Selection::new(ty, start, s_side);
        sel.update(end, e_side);
        self.term.selection = Some(sel);
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    // ----- introspection --------------------------------------------------

    /// Where and how to draw the cursor, or `None` when it is hidden or
    /// scrolled out of view.
    pub fn cursor(&self) -> Option<CursorInfo> {
        let content = self.term.renderable_content();
        if content.cursor.shape == CursorShape::Hidden {
            return None;
        }
        let point = term::point_to_viewport(content.display_offset, content.cursor.point)?;
        if point.line >= self.rows as usize || point.column.0 >= self.cols as usize {
            return None;
        }
        let blinking = self.term.cursor_style().blinking;
        let style = if self.in_copy_mode() {
            2
        } else {
            match content.cursor.shape {
                CursorShape::Block => 2 - blinking as u8,
                CursorShape::Underline => 4 - blinking as u8,
                CursorShape::Beam => 6 - blinking as u8,
                _ => 0,
            }
        };
        Some(CursorInfo { col: point.column.0 as u16, row: point.line as u16, style })
    }

    /// Process group in the foreground of this pane's terminal.
    pub fn foreground_pid(&self) -> Option<i32> {
        self.master.process_group_leader().filter(|p| *p > 0).or(self.pid.map(|p| p as i32))
    }

    pub fn cwd(&self) -> Option<PathBuf> {
        self.foreground_pid()
            .and_then(procinfo::cwd)
            .or_else(|| self.pid.and_then(|p| procinfo::cwd(p as i32)))
            .or_else(|| self.osc_cwd.clone())
    }

    /// Snapshot of the PIDs to inspect off-thread for `apply_poll`.
    /// Returns `None` during the initial 300ms grace period after spawn.
    pub fn poll_target(&self) -> Option<(Option<i32>, Option<i32>)> {
        if self.spawned.elapsed() < Duration::from_millis(300) {
            return None;
        }
        Some((self.foreground_pid(), self.pid.map(|p| p as i32)))
    }

    /// Apply foreground program name, directory, git branch and detected agent
    /// gathered off-thread. Returns true when any of them changed.
    pub fn apply_poll(
        &mut self,
        fg: Option<i32>,
        name: Option<String>,
        place: Option<(PathBuf, Option<String>)>,
        agent: Option<String>,
    ) -> bool {
        let mut changed = false;
        if !self.title.is_empty() && self.title_owner != fg {
            self.title.clear();
            changed = true;
        }
        if let Some(n) = name {
            if n != self.name {
                self.name = n;
                changed = true;
            }
        }
        if agent != self.agent {
            let was_agent = self.agent.is_some();
            self.agent = agent;
            if self.agent.is_some() && self.status_since.is_none() {
                self.status_since = Some(Instant::now());
            } else if was_agent && self.agent.is_none() {
                self.program_status = None;
                self.status_explicit = false;
                self.status_note = None;
                self.status_since = None;
                self.attention = false;
                self.progress = None;
                self.burst_started_at = None;
                self.burst_bytes = 0;
            }
            changed = true;
        }
        let place = match (&self.name, &self.osc_cwd, place) {
            // Over SSH, `/proc` only sees the local `ssh` process's CWD; prefer
            // the remote shell's OSC 7 directory when available.
            (name, Some(remote), _) if name == "ssh" => Some((remote.clone(), None)),
            (_, Some(osc), None) => Some((osc.clone(), None)),
            (_, _, p) => p,
        };
        if place != self.place {
            self.place = place;
            changed = true;
        }
        changed
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        // Closing the pty hangs up the foreground job. Also tell the child's
        // process group directly, and insist if it ignores the hint. The pid is
        // only signalled while the child is unreaped, so it cannot have been reused.
        let Some(pid) = self.pid.map(|p| p as i32).filter(|p| *p > 1) else { return };
        if self.reaped.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: plain signal delivery to a child process group we spawned.
        unsafe {
            libc::kill(-pid, libc::SIGHUP);
            libc::kill(pid, libc::SIGHUP);
        }
        let reaped = self.reaped.clone();
        let _ = thread::Builder::new().name("pane-reap".into()).spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            if !reaped.load(Ordering::SeqCst) {
                // SAFETY: as above.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        });
    }
}

/// Variables naming the terminal nerdmux runs in, kept out of panes.
const OUTER_TERMINAL_VARS: &[&str] = &[
    "VTE_VERSION",
    "GNOME_TERMINAL_SCREEN",
    "GNOME_TERMINAL_SERVICE",
    "PTYXIS_VERSION",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_SOCKET",
    "ALACRITTY_LOG",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "KITTY_LISTEN_ON",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_EXECUTABLE",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "WT_SESSION",
    "WT_PROFILE_ID",
];

const SHELLS: &[&str] = &["bash", "zsh", "fish", "sh", "dash", "ksh", "mksh", "tcsh", "csh", "nu", "elvish", "xonsh"];

fn base_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).trim_start_matches('-').to_string()
}

fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
