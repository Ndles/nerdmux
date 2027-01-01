//! The server: owns every session, window and pane, and draws for each
//! attached client. Runs as a background process so sessions outlive the
//! terminal they were started from.

use crate::config::{Config, StatusPos};
use crate::input;
use crate::keys::{self, Action, Direction};
use crate::layout::{self, Axis, Geometry, Node, PaneId, Preset};
use crate::overlay::{
    Confirm, Kill, Overlay, PickItem, Picker, Prompt, PromptKind, SessionId, Target, TextEdit, TextInput, WindowId,
};
use crate::pane::{Notice, Pane, PaneEvent, SpawnOpts};
use crate::proto::{
    read_msg, write_msg, Key, KeyCode, Mouse, MouseButton, MouseKind, Request, ALT, C2S, CTRL, PROTOCOL_VERSION, S2C,
    SHIFT, SUPER,
};
use crate::render::Caps;
use crate::settings;
use alacritty_terminal::index::Point;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::cell::Hyperlink;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vi_mode::ViMotion;
use base64::Engine;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod restore;

pub type ClientId = u32;

/// Minimum time between two frames sent to clients.
const FRAME: Duration = Duration::from_millis(8);
const MESSAGE_TIME: Duration = Duration::from_millis(2500);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// Frames a client may have in flight before it is considered behind.
const MAX_BACKLOG: usize = 2;
const STALE_POLL: Duration = Duration::from_millis(30);
/// Maximum number of unauthenticated connections awaiting `Hello`.
const MAX_PENDING_CONNS: usize = 64;

type PanePollEntry = (PaneId, Option<i32>, Option<String>, Option<(PathBuf, Option<String>)>, Option<String>);

pub enum Event {
    PtyWake,
    NewClient(UnixStream),
    ClientMsg(ClientId, C2S),
    ClientGone(ClientId),
    GnomeCheck(ClientId, Option<bool>),
    PaneInfo(Vec<PanePollEntry>),
    Wake,
}

/// A client waiting for a pane to end. A program's exit can overtake its last
/// output, so the pane stays until both have arrived. Its exit normally hangs up
/// the terminal, which ends the output too; `grace` is the backstop, so that a
/// terminal left open some other way cannot keep the client waiting forever.
struct RunWait {
    client: ClientId,
    link: Link,
    eof: bool,
    exited: bool,
    grace: Option<Instant>,
    deadline: Option<Instant>,
    timeout: u32,
}

/// How long the rest of a finished program's output gets to arrive.
const RUN_GRACE: Duration = Duration::from_millis(300);
/// `nerdmux run`: the program outlived `--timeout`, and is still running.
const RUN_TIMED_OUT: i32 = 124;
/// `nerdmux run`: nerdmux itself failed, so no program's code is to be had.
const RUN_FAILED: i32 = 125;

#[derive(Clone)]
pub struct Window {
    pub id: WindowId,
    /// Name given by the user; otherwise the foreground program's name is shown.
    pub name: Option<String>,
    pub layout: Node,
    pub active: PaneId,
    pub last: Option<PaneId>,
    pub zoomed: bool,
    /// Typing goes to every pane of the window.
    pub sync: bool,
    pub preset: Option<Preset>,
    pub bell: bool,
}

impl Window {
    /// Where the split layout goes inside the window `area`.
    pub fn layout_area(&self, area: Rect, pad: Pad) -> Rect {
        pane_area(area, pad, self.layout.count())
    }

    pub fn geometry(&self, area: Rect, pad: Pad) -> Geometry {
        if self.zoomed {
            Geometry { panes: vec![(self.active, pane_area(area, pad, 1))], seps: Vec::new() }
        } else {
            self.layout.geometry(self.layout_area(area, pad))
        }
    }
}

/// Cells kept free around the panes: `padding` columns either side and
/// `padding_rows` rows on the edge away from the status bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pad {
    pub x: u16,
    pub top: u16,
    pub bottom: u16,
}

impl Pad {
    pub fn new(config: &Config) -> Pad {
        let (x, y) = (config.padding, config.padding_rows);
        match config.status {
            StatusPos::Top => Pad { x, top: 0, bottom: y },
            _ => Pad { x, top: y, bottom: 0 },
        }
    }
}

/// Where the panes of a window with `count` of them go inside `area`.
/// Several panes keep a ring of one cell around them, so the focused one can
/// be outlined on every side; where there is padding, the ring takes its
/// outer cells, so the text starts in the same place with one pane or many.
pub fn pane_area(area: Rect, pad: Pad, count: usize) -> Rect {
    // A small terminal keeps every cell for the panes.
    let x = if area.width < pad.x.saturating_mul(2).saturating_add(20) { 0 } else { pad.x };
    let (mut top, mut bottom) = (pad.top, pad.bottom);
    if area.height < top.saturating_add(bottom).saturating_add(8) {
        (top, bottom) = (0, 0);
    }
    let ring = count >= 2 && area.width >= 8 && area.height >= 5;
    let (x, top, bottom) = if ring { (x.max(1), top.max(1), bottom.max(1)) } else { (x, top, bottom) };
    Rect::new(area.x + x, area.y + top, area.width - 2 * x, area.height - top - bottom)
}

pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub windows: Vec<Window>,
    pub active: WindowId,
    pub last: Option<WindowId>,
    pub cols: u16,
    pub rows: u16,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// Higher means used more recently.
    pub used: u64,
    /// The client that used it last attached with `--plain`: no status bar.
    pub plain: bool,
    /// Persistent floating scratchpad pane for this session, if spawned.
    pub scratch: Option<PaneId>,
}

impl Session {
    /// Where the status bar goes: nowhere while a plain client drives it.
    pub fn status(&self, config: &Config) -> StatusPos {
        if self.plain {
            StatusPos::Off
        } else {
            config.status
        }
    }

    pub fn active_index(&self) -> usize {
        self.windows.iter().position(|w| w.id == self.active).unwrap_or(0)
    }

    pub fn window(&self) -> &Window {
        &self.windows[self.active_index()]
    }

    pub fn window_mut(&mut self) -> &mut Window {
        let i = self.active_index();
        &mut self.windows[i]
    }

    pub fn select(&mut self, wid: WindowId) {
        if wid != self.active && self.windows.iter().any(|w| w.id == wid) {
            self.last = Some(self.active);
            self.active = wid;
        }
        self.window_mut().bell = false;
    }
}

pub struct Prefix {
    pub since: Instant,
    /// Set while a repeatable action keeps the prefix armed.
    pub repeat_until: Option<Instant>,
    /// Whether the key hints are on screen yet.
    pub shown: bool,
}

#[derive(Clone)]
pub enum Drag {
    Border { path: Vec<bool>, area: Rect, axis: Axis },
    Select { pane: PaneId, start: Point, ty: SelectionType },
    Forward { pane: PaneId },
}

/// The sending half of a client connection. `queued` counts messages the
/// writer thread has not finished writing, so the server can tell when a
/// client is not keeping up. `exit` guarantees a final `Exit` is delivered
/// even when the frame queue is full.
#[derive(Clone)]
pub struct Link {
    tx: SyncSender<S2C>,
    queued: Arc<AtomicUsize>,
    exit: Arc<Mutex<Option<(String, i32)>>>,
}

impl Link {
    fn send(&self, msg: S2C) -> Result<(), TrySendError<S2C>> {
        self.queued.fetch_add(1, Ordering::SeqCst);
        self.tx.try_send(msg).inspect_err(|_| {
            self.queued.fetch_sub(1, Ordering::SeqCst);
        })
    }

    fn send_exit(&self, message: String, code: i32) {
        if let Err(TrySendError::Full(S2C::Exit { message, code })) = self.send(S2C::Exit { message, code }) {
            if let Ok(mut slot) = self.exit.lock() {
                *slot = Some((message, code));
            }
        }
    }

    fn backlog(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }
}

pub struct Client {
    pub id: ClientId,
    link: Link,
    /// A frame was skipped because the client was behind; draw when it catches up.
    stale: bool,
    pub cols: u16,
    pub rows: u16,
    pub session: SessionId,
    pub last_session: Option<SessionId>,
    /// What this client's terminal currently shows.
    pub prev: Buffer,
    /// The link of each cell of `prev`.
    pub prev_links: Vec<Option<Hyperlink>>,
    pub full_redraw: bool,
    pub prefix: Option<Prefix>,
    pub overlay: Option<Overlay>,
    /// A prompt or confirmation opened from the session manager is showing;
    /// the manager comes back when it closes, with this session selected.
    pub back_to_sessions: Option<SessionId>,
    pub message: Option<(String, Instant)>,
    /// Clickable window tabs in the status bar: (first column, end column, window).
    pub tabs: Vec<(u16, u16, WindowId)>,
    /// Clickable cross-session agent status pill in the status bar: (first col, end col).
    pub agent_pill: Option<(u16, u16)>,
    pub drag: Option<Drag>,
    last_click: Option<(Instant, u16, u16, u8)>,
    /// Cursor state last sent to the terminal: (col, row, DECSCUSR style).
    pub cursor: Option<(u16, u16, u8)>,
    pub cursor_style: u8,
    pub any_motion: bool,
    /// Raw bytes to pass through with the next frame (bell, clipboard).
    pub pending: Vec<u8>,
    /// Title last sent to the client's terminal.
    pub title: String,
    /// What the client's terminal can show.
    pub caps: Caps,
    /// Attached with `--plain`: no status bar, no key bindings, every key
    /// goes to the pane.
    pub plain: bool,
}

pub struct Server {
    pub config: Config,
    /// GNOME held Alt+Space on the desktop the last client attached from.
    gnome_took_leader: bool,
    pub sessions: Vec<Session>,
    pub panes: HashMap<PaneId, Pane>,
    pub clients: BTreeMap<ClientId, Client>,
    /// Connections that have not said hello yet.
    conns: HashMap<ClientId, Link>,
    /// Sessions whose panes must be resized before the next frame.
    layout_pending: BTreeSet<SessionId>,
    /// Panes started by `nerdmux run`, whose client is waiting for them to end.
    runs: HashMap<PaneId, RunWait>,
    tx: SyncSender<Event>,
    /// Dedicated PTY event channel + coalesced queue so noisy panes never
    /// starve client input, `accept`, or `kill-server`.
    pty_tx: SyncSender<PaneEvent>,
    pty_queue: Arc<Mutex<VecDeque<PaneEvent>>>,
    /// Prevents piling up background CWD/git poll threads if a mount stalls.
    poll_busy: Arc<AtomicBool>,
    /// Number of client writer threads still running, waited on briefly at
    /// shutdown so queued `S2C::Exit` replies flush before `process::exit`.
    writers: Arc<AtomicUsize>,
    socket: String,
    next_id: u32,
    clock: u64,
    paste_buffer: String,
    auto_copy_command: Option<String>,
    dirty: bool,
    shutdown: Option<String>,
    started: Instant,
    had_session: bool,
    last_poll: Instant,
    /// When the shared theme or config file last changed, to follow edits made
    /// elsewhere (by hand, or by another tool).
    theme_changed: (Option<std::time::SystemTime>, Option<std::time::SystemTime>),
    /// The snapshot of the sessions kept on disk, and restoring from it.
    snap: restore::SnapState,
}

/// Where windows are drawn inside a `cols` x `rows` terminal.
pub fn window_area(status: StatusPos, cols: u16, rows: u16) -> Rect {
    match status {
        StatusPos::Off => Rect::new(0, 0, cols, rows),
        _ if rows < 2 => Rect::new(0, 0, cols, rows),
        StatusPos::Top => Rect::new(0, 1, cols, rows - 1),
        StatusPos::Bottom => Rect::new(0, 0, cols, rows - 1),
    }
}

/// A path with the home directory written as `~`.
/// When the shared theme and config files last changed; `None` while absent.
fn theme_mtime() -> (Option<std::time::SystemTime>, Option<std::time::SystemTime>) {
    let mtime = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    (mtime(crate::config::shared_theme_path()), mtime(crate::config::config_path()))
}

/// What the panel says after writing `key`: where it went, for a theme
/// color, and that nerdmux keeps a color of its own over a shared one.
fn saved_text(panel: &settings::Panel, key: &str, done: &str) -> String {
    if !key.starts_with("theme.") {
        return format!("{key} {done}");
    }
    match panel.scope {
        settings::Scope::Own => format!("{key} {done} for nerdmux only"),
        settings::Scope::Shared if panel.custom_keys.iter().any(|k| k == key) => {
            format!("{key} {done} for all Nërd tools; nerdmux keeps its own (Tab, then Del, drops it)")
        }
        settings::Scope::Shared => format!("{key} {done} for all Nërd tools"),
    }
}

pub fn tidy_path(path: &std::path::Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let s = path.to_string_lossy().into_owned();
    match s.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => s,
    }
}

pub fn window_title(win: &Window, panes: &HashMap<PaneId, Pane>) -> String {
    match &win.name {
        Some(n) => n.clone(),
        None => panes.get(&win.active).map(|p| p.name.clone()).unwrap_or_default(),
    }
}

/// The leader used while GNOME holds Alt+Space.
const GNOME_LEADER: Key = Key::ctrl(' ');

/// GNOME binds Alt+Space to the window menu and takes it before the
/// terminal sees it. Only asked of a desktop the client sits on, not over
/// ssh; `None` when the client is not on a GNOME desktop.
fn gnome_takes_alt_space(env: &[(String, String)]) -> Option<bool> {
    let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let gnome = get("XDG_CURRENT_DESKTOP").is_some_and(|d| d.to_ascii_lowercase().contains("gnome"));
    if !gnome || get("SSH_CONNECTION").is_some() {
        return None;
    }
    let out = std::process::Command::new("gsettings")
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .args(["get", "org.gnome.desktop.wm.keybindings", "activate-window-menu"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).to_ascii_lowercase().contains("<alt>space"))
}

fn find_in_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

fn detect_copy_command() -> Option<String> {
    if cfg!(target_os = "macos") {
        return Some("pbcopy".into());
    }
    let has = |var: &str| std::env::var_os(var).is_some_and(|v| !v.is_empty());
    if has("WAYLAND_DISPLAY") && find_in_path("wl-copy") {
        return Some("wl-copy".into());
    }
    if has("DISPLAY") {
        if find_in_path("xclip") {
            return Some("xclip -selection clipboard -in".into());
        }
        if find_in_path("xsel") {
            return Some("xsel --clipboard --input".into());
        }
    }
    None
}

fn run_copy_command(cmd: String, text: String) {
    let _ = thread::Builder::new().name("copy".into()).spawn(move || {
        use std::process::{Command, Stdio};
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    });
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(|c| c.is_control())
}

impl Server {
    /// `terminating` is set when the server is told to stop (SIGTERM).
    pub fn new(socket: String, tx: SyncSender<Event>, terminating: Arc<AtomicBool>) -> Server {
        let now = Instant::now();
        let (pty_tx, pty_rx) = mpsc::sync_channel::<PaneEvent>(256);
        let pty_queue: Arc<Mutex<VecDeque<PaneEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
        let queue = pty_queue.clone();
        let wake_tx = tx.clone();
        let _ = thread::Builder::new().name("pty-mux".into()).spawn(move || {
            for ev in pty_rx {
                let notify = if let Ok(mut q) = queue.lock() {
                    let was_empty = q.is_empty();
                    match (q.back_mut(), ev) {
                        (Some(PaneEvent::Output(prev_id, prev_bytes)), PaneEvent::Output(id, bytes))
                            if *prev_id == id && prev_bytes.len() < 256 * 1024 =>
                        {
                            prev_bytes.extend_from_slice(&bytes);
                        }
                        (_, ev) => q.push_back(ev),
                    }
                    was_empty
                } else {
                    break;
                };
                if notify && wake_tx.try_send(Event::PtyWake).is_err() {
                    // Main channel full or disconnected; if disconnected, stop.
                    if matches!(wake_tx.try_send(Event::PtyWake), Err(TrySendError::Disconnected(_))) {
                        break;
                    }
                }
            }
        });
        let mut server = Server {
            config: Config::load(),
            gnome_took_leader: false,
            sessions: Vec::new(),
            panes: HashMap::new(),
            clients: BTreeMap::new(),
            conns: HashMap::new(),
            layout_pending: BTreeSet::new(),
            runs: HashMap::new(),
            tx,
            pty_tx,
            pty_queue,
            poll_busy: Arc::new(AtomicBool::new(false)),
            writers: Arc::new(AtomicUsize::new(0)),
            socket,
            next_id: 1,
            clock: 1,
            paste_buffer: String::new(),
            auto_copy_command: detect_copy_command(),
            dirty: false,
            shutdown: None,
            started: now,
            had_session: false,
            last_poll: now,
            theme_changed: theme_mtime(),
            snap: restore::SnapState::new(terminating),
        };
        server.snapshot_start();
        server
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn bump(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    // ===== main loop ========================================================

    pub fn run(mut self, rx: Receiver<Event>) {
        let mut last_render = Instant::now() - Duration::from_secs(1);
        let mut panics = 0u32;
        loop {
            // Told to stop: leave at once, before handling the panes that
            // end along with us, so the snapshot keeps them.
            if self.snap.terminating() {
                break;
            }
            let now = Instant::now();
            let mut deadline = now + Duration::from_millis(500);
            if self.dirty {
                deadline = deadline.min(last_render + FRAME);
            }
            if let Some(t) = self.next_timer() {
                deadline = deadline.min(t);
            }
            let first = match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            // A bug in handling one event must not take every session down
            // with it: log the panic and carry on.
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(ev) = first {
                    self.handle(ev);
                    let batch = Instant::now();
                    while batch.elapsed() < Duration::from_millis(4) && !self.snap.terminating() {
                        match rx.try_recv() {
                            Ok(ev) => self.handle(ev),
                            Err(_) => break,
                        }
                    }
                }
                self.tick(Instant::now());
                if self.shutdown.is_none() && self.dirty && last_render.elapsed() >= FRAME {
                    self.render_all();
                    last_render = Instant::now();
                    self.dirty = false;
                }
            }));
            match step {
                Ok(()) => panics = 0,
                Err(_) => {
                    panics += 1;
                    eprintln!("nerdmux: recovered from an internal error ({panics})");
                    for c in self.clients.values_mut() {
                        c.full_redraw = true;
                        c.overlay = None;
                    }
                    self.dirty = true;
                    if panics > 20 {
                        self.snap.failed = true;
                        self.shutdown = Some("[nerdmux server failed]".into());
                    }
                }
            }
            if self.shutdown.is_some() {
                break;
            }
        }
        // Stop being reachable first, so a client arriving now starts a
        // fresh server instead of talking to one that is on its way out.
        let _ = std::fs::remove_file(&self.socket);
        let message = self.shutdown.take().unwrap_or_else(|| "[server exited]".into());
        for (_, c) in std::mem::take(&mut self.clients) {
            c.link.send_exit(message.clone(), 0);
        }
        for (pid, run) in std::mem::take(&mut self.runs) {
            let msg = format!("nerdmux: pane {pid} was closed before its program ended");
            run.link.send_exit(msg, RUN_FAILED);
        }
        self.conns.clear();
        self.panes.clear();
        // Wait for writer threads to deliver queued goodbyes before exiting.
        let flush_until = Instant::now() + Duration::from_millis(500);
        while self.writers.load(Ordering::SeqCst) > 0 && Instant::now() < flush_until {
            thread::sleep(Duration::from_millis(5));
        }
        self.snapshot_end();
    }

    fn next_timer(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut consider = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        for run in self.runs.values() {
            run.grace.into_iter().chain(run.deadline).for_each(&mut consider);
        }
        for c in self.clients.values() {
            if let Some(p) = &c.prefix {
                match p.repeat_until {
                    Some(t) => consider(t),
                    None if !p.shown => consider(p.since + self.config.which_key_delay),
                    None => {}
                }
            }
            if let Some((_, until)) = &c.message {
                consider(*until);
            }
            if c.stale {
                consider(Instant::now() + STALE_POLL);
            }
        }
        for p in self.panes.values() {
            if let Some(t) = p.sync_deadline() {
                consider(t);
            }
        }
        if let Some(t) = self.snap.next_timer() {
            consider(t);
        }
        next
    }

    /// Note the end of a pane's output or program. False when no client is
    /// waiting for this pane, which then closes as usual.
    fn run_ended(&mut self, id: PaneId, eof: bool) -> bool {
        let Some(run) = self.runs.get_mut(&id) else { return false };
        if eof {
            run.eof = true;
        } else {
            run.exited = true;
            run.grace = Some(Instant::now() + RUN_GRACE);
        }
        if run.eof && run.exited {
            self.finish_run(id);
        }
        true
    }

    /// Answer the client waiting for a pane that has ended, and close the pane.
    fn finish_run(&mut self, id: PaneId) {
        let Some(run) = self.runs.remove(&id) else { return };
        let Some(pane) = self.panes.get(&id) else { return };
        let text = pane.capture(None);
        let code = pane.exit_code().map_or(RUN_FAILED, |code| code as i32);
        send_text(&run.link, text);
        let _ = run.link.send(S2C::Exit { message: String::new(), code });
        self.close_pane(id);
    }

    /// Runs whose time is up, and panes closed while a client waited for them.
    fn check_runs(&mut self, now: Instant) {
        let ids: Vec<PaneId> = self.runs.keys().copied().collect();
        for id in ids {
            let run = &self.runs[&id];
            let (grace_over, timed_out) = (run.grace.is_some_and(|t| now >= t), run.deadline.is_some_and(|t| now >= t));
            if !self.panes.contains_key(&id) {
                let run = self.runs.remove(&id).expect("listed above");
                let message = format!("nerdmux: pane {id} was closed before its program ended");
                let _ = run.link.send(S2C::Exit { message, code: RUN_FAILED });
            } else if grace_over {
                self.finish_run(id);
            } else if timed_out {
                let run = self.runs.remove(&id).expect("listed above");
                send_text(&run.link, self.panes[&id].capture(None));
                let message = format!("nerdmux: still running in pane {id} after {}s", run.timeout);
                let _ = run.link.send(S2C::Exit { message, code: RUN_TIMED_OUT });
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        self.check_runs(now);
        let delay = self.config.which_key_delay;
        for c in self.clients.values_mut() {
            if c.stale && c.link.backlog() < MAX_BACKLOG {
                self.dirty = true;
            }
            if c.message.as_ref().is_some_and(|(_, until)| now >= *until) {
                c.message = None;
                self.dirty = true;
            }
            if let Some(p) = c.prefix.as_mut() {
                match p.repeat_until {
                    Some(t) if now >= t => {
                        c.prefix = None;
                        self.dirty = true;
                    }
                    None if !p.shown && now >= p.since + delay => {
                        p.shown = true;
                        self.dirty = true;
                    }
                    _ => {}
                }
            }
        }
        let mut stale_notices: Vec<(PaneId, Vec<Notice>)> = Vec::new();
        for (&id, p) in self.panes.iter_mut() {
            if let Some(notices) = p.flush_stale_sync(now) {
                self.dirty = true;
                if !notices.is_empty() {
                    stale_notices.push((id, notices));
                }
            }
        }
        for (id, notices) in stale_notices {
            for n in notices {
                match n {
                    Notice::Bell => self.bell(id),
                    Notice::Clipboard(text) => self.set_clipboard(text, None),
                }
            }
        }
        if now.duration_since(self.last_poll) >= Duration::from_millis(500) {
            self.last_poll = now;
            let changed = theme_mtime();
            if changed != self.theme_changed {
                self.theme_changed = changed;
                for c in self.clients.values_mut() {
                    if let Some(Overlay::Settings(panel)) = c.overlay.as_mut() {
                        panel.reread();
                    }
                }
                if let Some(problem) = self.reload_config() {
                    let ids: Vec<ClientId> = self.clients.keys().copied().collect();
                    for cid in ids {
                        self.message(Some(cid), problem.clone());
                    }
                }
                self.dirty = true;
            }
            // Advance passive agent status (working -> done/idle after quiet period).
            let focused_panes: BTreeSet<PaneId> = self
                .clients
                .values()
                .filter_map(|c| self.sessions.iter().find(|s| s.id == c.session).map(|s| s.window().active))
                .collect();
            for (&pid, pane) in &mut self.panes {
                if pane.tick_passive_status(now, focused_panes.contains(&pid)) {
                    self.dirty = true;
                }
            }
            // Poll foreground program name, CWD, git branch and agent identity off the
            // main loop so a stalled NFS/FUSE mount can never freeze the server.
            if self.poll_busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                let mut targets: Vec<(PaneId, Option<i32>, Option<i32>)> = Vec::new();
                for s in &self.sessions {
                    for w in &s.windows {
                        for pid in w.layout.panes() {
                            if let Some((fg, shell_pid)) = self.panes.get(&pid).and_then(|p| p.poll_target()) {
                                targets.push((pid, fg, shell_pid));
                            }
                        }
                    }
                }
                if targets.is_empty() {
                    self.poll_busy.store(false, Ordering::SeqCst);
                } else {
                    let tx = self.tx.clone();
                    let busy = self.poll_busy.clone();
                    let agents = self.config.agents.clone();
                    if thread::Builder::new()
                        .name("pane-poll".into())
                        .spawn(move || {
                            let results: Vec<PanePollEntry> = targets
                                .into_iter()
                                .map(|(id, fg, shell_pid)| {
                                    let name = fg.and_then(crate::procinfo::name);
                                    let cmdline = fg.and_then(crate::procinfo::cmdline);
                                    let agent =
                                        crate::procinfo::detect_agent(name.as_deref(), cmdline.as_deref(), &agents);
                                    let dir = fg
                                        .and_then(crate::procinfo::cwd)
                                        .or_else(|| shell_pid.and_then(crate::procinfo::cwd));
                                    let place = dir.map(|d| {
                                        let branch = crate::procinfo::git_branch(&d);
                                        (d, branch)
                                    });
                                    (id, fg, name, place, agent)
                                })
                                .collect();
                            busy.store(false, Ordering::SeqCst);
                            let _ = tx.send(Event::PaneInfo(results));
                        })
                        .is_err()
                    {
                        self.poll_busy.store(false, Ordering::SeqCst);
                    }
                }
            }
        }
        self.snapshot_tick(now);
        if self.shutdown.is_none() && self.sessions.is_empty() {
            let idle = self.clients.is_empty() && self.conns.is_empty();
            if self.had_session || (idle && now.duration_since(self.started) > Duration::from_secs(5)) {
                self.shutdown = Some("[exited]".into());
            }
        }
    }

    fn handle_pty_event(&mut self, ev: PaneEvent) {
        match ev {
            PaneEvent::Output(id, bytes) => {
                let Some(pane) = self.panes.get_mut(&id) else { return };
                let notices = pane.feed(&bytes);
                let prompt_ready = pane.prompt_ready;
                let notify = pane.pending_notify.take();
                self.dirty = true;
                self.snapshot_output(id, prompt_ready);
                if let Some((title, body)) = notify {
                    self.notify(id, title, body);
                }
                for n in notices {
                    match n {
                        Notice::Bell => self.bell(id),
                        Notice::Clipboard(text) => self.set_clipboard(text, None),
                    }
                }
            }
            PaneEvent::Eof(id) => {
                if !self.run_ended(id, true) {
                    self.close_pane(id);
                }
            }
            PaneEvent::Exit(id) => {
                if !self.run_ended(id, false) {
                    self.close_pane(id);
                }
            }
        }
    }

    fn drain_pty(&mut self) {
        let mut batch = Vec::new();
        let mut more = false;
        if let Ok(mut q) = self.pty_queue.lock() {
            for _ in 0..64 {
                match q.pop_front() {
                    Some(ev) => batch.push(ev),
                    None => break,
                }
            }
            more = !q.is_empty();
        }
        for ev in batch {
            self.handle_pty_event(ev);
        }
        if more {
            let _ = self.tx.try_send(Event::PtyWake);
        }
    }

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::PtyWake => self.drain_pty(),
            Event::NewClient(stream) => self.accept(stream),
            Event::ClientMsg(id, msg) => self.client_msg(id, msg),
            Event::ClientGone(id) => {
                self.conns.remove(&id);
                self.runs.retain(|_, r| r.client != id);
                if let Some(gone) = self.clients.remove(&id) {
                    if let Some(&other) =
                        self.clients.iter().find(|(_, c)| c.session == gone.session).map(|(cid, _)| cid)
                    {
                        self.adopt_client_size(other);
                    }
                    self.dirty = true;
                }
            }
            Event::GnomeCheck(id, taken) => {
                if let Some(taken) = taken {
                    self.gnome_took_leader = taken;
                    self.pick_leader();
                    let text = match (taken, self.config.prefix_chosen) {
                        (true, false) => Some(format!(
                            "GNOME keeps Alt+Space for its window menu, so the leader is {} here",
                            keys::key_label(GNOME_LEADER)
                        )),
                        (true, true) if self.config.prefix == Key::alt(' ') => Some(
                            "GNOME keeps Alt+Space for its window menu: free it, or set another prefix".to_string(),
                        ),
                        _ => None,
                    };
                    if let (Some(text), Some(c)) = (text, self.clients.get_mut(&id)) {
                        c.message = Some((text, Instant::now() + MESSAGE_TIME * 3));
                        self.dirty = true;
                    }
                }
            }
            Event::PaneInfo(entries) => {
                for (id, fg, name, place, agent) in entries {
                    if let Some(p) = self.panes.get_mut(&id) {
                        if p.apply_poll(fg, name, place, agent) {
                            self.dirty = true;
                        }
                    }
                }
            }
            Event::Wake => {}
        }
    }

    // ===== connections ======================================================

    fn accept(&mut self, stream: UnixStream) {
        if self.conns.len() >= MAX_PENDING_CONNS {
            return;
        }
        let id = self.id();
        let Ok(mut read_half) = stream.try_clone() else { return };
        let mut write_half = stream;
        let _ = read_half.set_read_timeout(Some(Duration::from_secs(5)));
        let events = self.tx.clone();
        let reader = thread::Builder::new().name(format!("client-{id}-read")).spawn(move || {
            let mut said_hello = false;
            loop {
                match read_msg::<_, C2S>(&mut read_half) {
                    Ok(msg) => {
                        if !said_hello && matches!(msg, C2S::Hello { .. }) {
                            said_hello = true;
                            let _ = read_half.set_read_timeout(None);
                        }
                        if events.send(Event::ClientMsg(id, msg)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = events.send(Event::ClientGone(id));
                        break;
                    }
                }
            }
        });
        if reader.is_err() {
            return;
        }
        // Frames go through a bounded queue: a client that stops reading
        // loses frames (and gets a full redraw later) instead of blocking
        // everyone else.
        let (tx, rx) = mpsc::sync_channel::<S2C>(16);
        let queued = Arc::new(AtomicUsize::new(0));
        let exit = Arc::new(Mutex::new(None));
        let written = queued.clone();
        let pending_exit = exit.clone();
        let writers = self.writers.clone();
        writers.fetch_add(1, Ordering::SeqCst);
        struct WriterGuard(Arc<AtomicUsize>);
        impl Drop for WriterGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let writer = thread::Builder::new().name(format!("client-{id}-write")).spawn(move || {
            let _guard = WriterGuard(writers);
            let mut sent_exit = false;
            for msg in rx {
                let last = matches!(msg, S2C::Exit { .. });
                let failed = write_msg(&mut write_half, &msg).is_err();
                written.fetch_sub(1, Ordering::SeqCst);
                if last {
                    sent_exit = true;
                    break;
                }
                if failed {
                    break;
                }
                if let Some((message, code)) = pending_exit.lock().ok().and_then(|mut s| s.take()) {
                    let _ = write_msg(&mut write_half, &S2C::Exit { message, code });
                    sent_exit = true;
                    break;
                }
            }
            if !sent_exit {
                if let Some((message, code)) = pending_exit.lock().ok().and_then(|mut s| s.take()) {
                    let _ = write_msg(&mut write_half, &S2C::Exit { message, code });
                }
            }
            let _ = write_half.shutdown(std::net::Shutdown::Both);
        });
        match writer {
            Ok(_) => {
                self.conns.insert(id, Link { tx, queued, exit });
            }
            Err(_) => {
                self.writers.fetch_sub(1, Ordering::SeqCst);
                // Unblock the already-spawned reader thread immediately.
                let _ = self.tx.try_send(Event::ClientGone(id));
            }
        }
    }

    fn client_msg(&mut self, id: ClientId, msg: C2S) {
        match msg {
            C2S::Hello { version, cols, rows, cwd, env, request } => {
                let Some(link) = self.conns.remove(&id) else { return };
                if version != PROTOCOL_VERSION && !matches!(request, Request::KillServer | Request::KillServerSave) {
                    let message =
                        "nerdmux: this client and the running server are different versions; run `nerdmux kill-server` and start again"
                            .to_string();
                    link.send_exit(message, 1);
                    return;
                }
                self.hello(id, link, cols, rows, cwd, env, request);
            }
            // Input must never overtake a resize: a program has to learn
            // its new size before it sees keys typed after the change.
            C2S::Key(key) => {
                self.flush_layout();
                self.on_key(id, key.normalized());
            }
            C2S::Mouse(m) => {
                if !matches!(m.kind, MouseKind::Drag(_)) {
                    self.flush_layout();
                }
                self.on_mouse(id, m);
            }
            C2S::Paste(text) => {
                self.flush_layout();
                self.on_paste(id, text);
            }
            C2S::Resize(cols, rows) => {
                let popup_pid = if let Some(c) = self.clients.get_mut(&id) {
                    c.cols = cols.max(1);
                    c.rows = rows.max(1);
                    c.prev = Buffer::empty(Rect::new(0, 0, c.cols, c.rows));
                    c.prev_links = vec![None; c.prev.content.len()];
                    c.full_redraw = true;
                    match c.overlay {
                        Some(Overlay::Popup { pane, .. }) => Some((pane, c.cols, c.rows)),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((pid, c, r)) = popup_pid {
                    let inner = crate::render::popup_inner_rect(c, r);
                    if let Some(p) = self.panes.get_mut(&pid) {
                        p.resize(inner.width, inner.height);
                    }
                }
                if self.clients.contains_key(&id) {
                    self.adopt_client_size(id);
                    self.dirty = true;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hello(
        &mut self,
        id: ClientId,
        link: Link,
        cols: u16,
        rows: u16,
        cwd: String,
        env: Vec<(String, String)>,
        request: Request,
    ) {
        let reply = |message: String, code: i32| {
            link.send_exit(message, code);
        };
        let caps = Caps::detect(&env);
        let attaching =
            matches!(request, Request::New { detached: false, .. } | Request::Attach { .. } | Request::Restore);
        let gnome_env = if attaching { Some(env.clone()) } else { None };
        match request {
            Request::List => {
                let mut out = String::new();
                for s in &self.sessions {
                    let panes: usize = s.windows.iter().map(|w| w.layout.count()).sum();
                    let attached = self.clients.values().filter(|c| c.session == s.id).count();
                    out.push_str(&format!(
                        "{}: {} window{}, {} pane{}{}\n",
                        s.name,
                        s.windows.len(),
                        if s.windows.len() == 1 { "" } else { "s" },
                        panes,
                        if panes == 1 { "" } else { "s" },
                        if attached > 0 { " (attached)" } else { "" }
                    ));
                }
                reply(out.trim_end().to_string(), 0);
            }
            Request::KillServer => {
                self.snap.clean = true;
                reply(String::new(), 0);
                self.shutdown = Some("[server exited]".into());
            }
            Request::Save => match self.save_sessions_now() {
                Ok(n) => reply(format!("saved {n} session{}", if n == 1 { "" } else { "s" }), 0),
                Err(e) => reply(format!("nerdmux: {e}"), 1),
            },
            Request::KillServerSave => {
                let msg = match self.save_sessions_now() {
                    Ok(n) => format!("saved {n} session{}", if n == 1 { "" } else { "s" }),
                    Err(e) => {
                        reply(format!("nerdmux: {e}"), 1);
                        return;
                    }
                };
                self.snap.clean = true;
                reply(msg, 0);
                self.shutdown = Some("[server saved and exited]".into());
            }
            Request::KillSession { target } => match self.find_session(&target) {
                Some(sid) => {
                    self.remove_session(sid);
                    reply(String::new(), 0);
                }
                None => reply(format!("nerdmux: no session named {target:?}"), 1),
            },
            Request::New { name, command, detached } => {
                match self.create_session(name, command, cwd, env, cols, rows) {
                    Ok(sid) if detached => {
                        let name = self.session_name(sid);
                        reply(format!("created session {name}"), 0);
                    }
                    Ok(sid) => self.attach(id, link.clone(), cols, rows, sid, caps, false),
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::Attach { target, create } => {
                let found = match &target {
                    Some(t) => match self.find_session(t) {
                        Some(sid) => Some(sid),
                        None => {
                            reply(format!("nerdmux: no session named {t:?}"), 1);
                            return;
                        }
                    },
                    None => self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id),
                };
                match found {
                    Some(sid) => self.attach(id, link.clone(), cols, rows, sid, caps, false),
                    None if create => match self.create_session(None, Vec::new(), cwd, env, cols, rows) {
                        Ok(sid) => {
                            self.note_placeholder(sid);
                            self.attach(id, link.clone(), cols, rows, sid, caps, false);
                        }
                        Err(e) => return reply(format!("nerdmux: {e}"), 1),
                    },
                    None => return reply("nerdmux: no sessions".into(), 1),
                }
                // After a crash or reboot, the first client is offered the
                // saved sessions.
                self.offer_restore(id, false);
            }
            Request::AttachPlain { target } => {
                // By exact name: a prefix could pick one of the user's own
                // sessions.
                let sid = match self.sessions.iter().find(|s| s.name == target).map(|s| s.id) {
                    Some(sid) => sid,
                    None => match self.create_session(Some(target), Vec::new(), cwd, env, cols, rows) {
                        Ok(sid) => sid,
                        Err(e) => return reply(format!("nerdmux: {e}"), 1),
                    },
                };
                self.attach(id, link.clone(), cols, rows, sid, caps, true);
            }
            Request::Restore => {
                let found = self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id);
                let sid = match found {
                    Some(sid) => sid,
                    None => match self.create_session(None, Vec::new(), cwd, env, cols, rows) {
                        Ok(sid) => {
                            self.note_placeholder(sid);
                            sid
                        }
                        Err(e) => return reply(format!("nerdmux: {e}"), 1),
                    },
                };
                self.attach(id, link.clone(), cols, rows, sid, caps, false);
                self.offer_restore(id, true);
            }
            Request::Action { target, pane, action } => {
                let Some(action) = Action::parse(&action) else {
                    reply(format!("nerdmux: unknown action {action:?}"), 1);
                    return;
                };
                let by_pane = pane.and_then(|p| {
                    self.sessions.iter().find(|s| s.windows.iter().any(|w| w.layout.contains(p))).map(|s| s.id)
                });
                let sid = match &target {
                    Some(t) => self.find_session(t),
                    None => by_pane.or_else(|| self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id)),
                };
                let Some(sid) = sid else {
                    reply("nerdmux: no such session".into(), 1);
                    return;
                };
                let cid = self.clients.values().find(|c| c.session == sid).map(|c| c.id);
                self.run_action(cid, sid, action);
                reply(String::new(), 0);
            }
            Request::Send { target, pane, text, enter, interrupt } => {
                match self.resolve_pane(target.as_deref(), pane) {
                    Ok(id) => {
                        let mut bytes = Vec::with_capacity(text.len() + 2);
                        if interrupt {
                            bytes.push(0x03);
                        }
                        bytes.extend_from_slice(text.as_bytes());
                        if enter {
                            bytes.push(b'\r');
                        }
                        self.panes[&id].write(bytes);
                        reply(String::new(), 0);
                    }
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::Capture { target, pane, lines } => match self.resolve_pane(target.as_deref(), pane) {
                Ok(id) => reply(self.panes[&id].capture(lines.map(|n| n as usize)), 0),
                Err(e) => reply(format!("nerdmux: {e}"), 1),
            },
            Request::Panes { target } => {
                let sid = match &target {
                    Some(t) => match self.find_session(t) {
                        Some(sid) => Some(sid),
                        None => return reply(format!("nerdmux: no session named {t:?}"), 1),
                    },
                    None => None,
                };
                reply(self.pane_table(sid), 0);
            }
            Request::Run { target, pane, name, timeout, command } => {
                if let Err(e) = self.start_run(id, &link, target.as_deref(), pane, name, timeout, command, cwd) {
                    reply(format!("nerdmux: {e}"), RUN_FAILED);
                }
            }
            Request::NewWindow { target, pane, name, reuse, command } => {
                let by_pane = pane.and_then(|p| {
                    self.sessions.iter().find(|s| s.windows.iter().any(|w| w.layout.contains(p))).map(|s| s.id)
                });
                let sid = match &target {
                    Some(t) => self.find_session(t),
                    None => by_pane.or_else(|| self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id)),
                };
                let Some(sid) = sid else {
                    reply("nerdmux: no such session".into(), 1);
                    return;
                };
                let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
                let session = self.sessions.iter_mut().find(|s| s.id == sid).expect("found above");
                let existing = name
                    .as_ref()
                    .filter(|_| reuse)
                    .and_then(|n| session.windows.iter().find(|w| w.name.as_ref() == Some(n)).map(|w| w.id));
                if let Some(wid) = existing {
                    session.select(wid);
                    self.dirty = true;
                    reply(String::new(), 0);
                    return;
                }
                let command = (!command.is_empty()).then_some(command);
                match self.new_window(sid, command, Some(PathBuf::from(cwd))) {
                    Ok(wid) => {
                        if let Some(w) =
                            self.sessions.iter_mut().flat_map(|s| s.windows.iter_mut()).find(|w| w.id == wid)
                        {
                            w.name = name;
                        }
                        reply(String::new(), 0);
                    }
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::Popup { target, pane, title, command } => {
                let by_pane = pane.and_then(|p| {
                    self.sessions.iter().find(|s| s.windows.iter().any(|w| w.layout.contains(p))).map(|s| s.id)
                });
                let sid = match &target {
                    Some(t) => self.find_session(t),
                    None => by_pane.or_else(|| self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id)),
                };
                let Some(sid) = sid else {
                    reply("nerdmux: no such session".into(), 1);
                    return;
                };
                let cid = self.clients.values().find(|c| c.session == sid && !c.plain).map(|c| c.id);
                let Some(cid) = cid else {
                    reply("nerdmux: no attached client for session".into(), 1);
                    return;
                };
                if command.is_empty() {
                    self.toggle_popup(cid, sid);
                    reply(String::new(), 0);
                } else {
                    let label =
                        title.unwrap_or_else(|| command[0].rsplit('/').next().unwrap_or(&command[0]).to_string());
                    match self.open_popup(cid, sid, label, Some(command), Some(PathBuf::from(cwd)), false) {
                        Ok(()) => reply(String::new(), 0),
                        Err(e) => reply(format!("nerdmux: {e}"), 1),
                    }
                }
            }
            Request::Split { target, pane, axis, command } => {
                let target_pane = match self.resolve_pane(target.as_deref(), pane) {
                    Ok(pid) => pid,
                    Err(e) => return reply(format!("nerdmux: {e}"), 1),
                };
                let Some((sid, wid)) = self.locate_pane(target_pane) else {
                    return reply("nerdmux: pane not found".into(), 1);
                };
                let axis = match axis {
                    1 => Some(Axis::Horizontal),
                    2 => Some(Axis::Vertical),
                    _ => None,
                };
                let cmd = (!command.is_empty()).then_some(command);
                match self.split_pane(sid, wid, target_pane, axis, cmd, Some(PathBuf::from(cwd))) {
                    Ok(new_pid) => reply(new_pid.to_string(), 0),
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::SaveLayout { target, pane, name } => {
                let by_pane = pane.and_then(|p| {
                    self.sessions.iter().find(|s| s.windows.iter().any(|w| w.layout.contains(p))).map(|s| s.id)
                });
                let sid = match &target {
                    Some(t) => self.find_session(t),
                    None => by_pane.or_else(|| self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id)),
                };
                let Some(sid) = sid else {
                    return reply("nerdmux: no such session".into(), 1);
                };
                match self.save_layout(sid, &name) {
                    Ok(path) => reply(format!("saved layout to {}", path.display()), 0),
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::Up { name, detached } => {
                let path = PathBuf::from(&cwd);
                match self.start_layout(&name, &env, &path, cols, rows) {
                    Ok(sid) if detached => {
                        let sname = self.session_name(sid);
                        reply(format!("started session {sname}"), 0);
                    }
                    Ok(sid) => self.attach(id, link.clone(), cols, rows, sid, caps, false),
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
            Request::Status { target, pane, status, message } => {
                let Some(parsed) = crate::status::ProgramStatus::parse(&status) else {
                    return reply(
                        format!(
                            "nerdmux: unknown status {status:?} (use working, blocked, done, error, idle, or clear)"
                        ),
                        1,
                    );
                };
                match self.resolve_pane(target.as_deref(), pane) {
                    Ok(pid) => {
                        let clean_msg = message
                            .map(|m| m.chars().filter(|c| !c.is_control()).take(200).collect::<String>())
                            .map(|m| m.trim().to_string())
                            .filter(|m| !m.is_empty());
                        let is_focused = self.pane_is_focused(pid);
                        if let Some(p) = self.panes.get_mut(&pid) {
                            p.set_status(parsed, clean_msg.clone(), true);
                            if is_focused && parsed == Some(crate::status::ProgramStatus::Done) {
                                p.attention = false;
                            }
                        }
                        if !is_focused && parsed.is_some_and(crate::status::ProgramStatus::needs_attention) {
                            if let Some((sid, wid)) = self.locate_pane(pid) {
                                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                                    if s.active != wid {
                                        if let Some(w) = s.windows.iter_mut().find(|w| w.id == wid) {
                                            w.bell = true;
                                        }
                                    }
                                }
                                if let Some(note) = clean_msg {
                                    let osc = format!("\x1b]9;{note}\x07");
                                    for c in self.clients.values_mut().filter(|c| c.session == sid) {
                                        c.pending.extend_from_slice(osc.as_bytes());
                                        c.message = Some((note.clone(), Instant::now() + MESSAGE_TIME * 2));
                                    }
                                }
                            }
                        }
                        self.dirty = true;
                        reply(String::new(), 0);
                    }
                    Err(e) => reply(format!("nerdmux: {e}"), 1),
                }
            }
        }
        if let Some(env) = gnome_env {
            if self.clients.contains_key(&id) {
                let tx = self.tx.clone();
                let _ = thread::Builder::new().name("gnome-check".into()).spawn(move || {
                    let taken = gnome_takes_alt_space(&env);
                    let _ = tx.send(Event::GnomeCheck(id, taken));
                });
            }
        }
    }

    /// The pane a request means: `pane` if given, else the active pane of
    /// `target` (`SESSION` or `SESSION:WINDOW`, by name or from 1), else of the
    /// session used last.
    fn resolve_pane(&self, target: Option<&str>, pane: Option<u32>) -> Result<PaneId, String> {
        if let Some(id) = pane {
            return if self.panes.contains_key(&id) { Ok(id) } else { Err(format!("no pane {id}")) };
        }
        let Some(target) = target else {
            let session = self.sessions.iter().max_by_key(|s| s.used).ok_or("no sessions")?;
            return Ok(session.window().active);
        };
        if let Some(sid) = self.find_session(target) {
            return self.active_pane(sid).ok_or_else(|| "no such session".to_string());
        }
        let no_session = || format!("no session named {target:?}");
        let (name, window) = target.rsplit_once(':').ok_or_else(no_session)?;
        let sid = self.find_session(name).ok_or_else(no_session)?;
        let session = self.sessions.iter().find(|s| s.id == sid).ok_or_else(no_session)?;
        let found = session.windows.iter().find(|w| w.name.as_deref() == Some(window)).or_else(|| {
            let index = window.parse::<usize>().ok()?.checked_sub(1)?;
            session.windows.get(index)
        });
        found.map(|w| w.active).ok_or_else(|| format!("no window {window:?} in session {name:?}"))
    }

    /// One line per pane, tab-separated: session, window number, window name,
    /// pane id, whether it is the session's active pane (1 or 0), columns, rows,
    /// working directory and foreground program.
    fn pane_table(&self, only: Option<SessionId>) -> String {
        let field = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let mut rows = Vec::new();
        for session in self.sessions.iter().filter(|s| only.is_none_or(|sid| s.id == sid)) {
            for (i, window) in session.windows.iter().enumerate() {
                for id in window.layout.panes() {
                    let Some(pane) = self.panes.get(&id) else { continue };
                    let active = window.id == session.active && window.active == id;
                    let (cols, rows_) = pane.size();
                    let cwd = pane.cwd().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                    let program = pane.foreground_pid().and_then(crate::procinfo::name).unwrap_or_default();
                    rows.push(format!(
                        "{}\t{}\t{}\t{id}\t{}\t{cols}\t{rows_}\t{}\t{}",
                        field(&session.name),
                        i + 1,
                        field(window.name.as_deref().unwrap_or_default()),
                        u8::from(active),
                        field(&cwd),
                        field(&program),
                    ));
                }
            }
        }
        rows.join("\n")
    }

    /// Open the window for `nerdmux run`, leaving the active window as it was,
    /// and note the client waiting for it.
    #[allow(clippy::too_many_arguments)]
    fn start_run(
        &mut self,
        client: ClientId,
        link: &Link,
        target: Option<&str>,
        pane: Option<u32>,
        name: Option<String>,
        timeout: Option<u32>,
        command: Vec<String>,
        cwd: String,
    ) -> Result<(), String> {
        if command.is_empty() {
            return Err("empty command".into());
        }
        let by_pane = pane
            .and_then(|p| self.sessions.iter().find(|s| s.windows.iter().any(|w| w.layout.contains(p))).map(|s| s.id));
        let sid = match target {
            Some(t) => self.find_session(t).ok_or_else(|| format!("no session named {t:?}"))?,
            None => {
                by_pane.or_else(|| self.sessions.iter().max_by_key(|s| s.used).map(|s| s.id)).ok_or("no sessions")?
            }
        };
        let session = self.sessions.iter().find(|s| s.id == sid).ok_or("no such session")?;
        let (active, last) = (session.active, session.last);
        let wid = self.new_window(sid, Some(command), Some(PathBuf::from(cwd)))?;
        let session = self.sessions.iter_mut().find(|s| s.id == sid).ok_or("no such session")?;
        session.active = active;
        session.last = last;
        let window = session.windows.iter_mut().find(|w| w.id == wid).ok_or("no such window")?;
        window.name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        let id = window.active;
        self.dirty = true;
        self.runs.insert(
            id,
            RunWait {
                client,
                link: link.clone(),
                eof: false,
                exited: false,
                grace: None,
                deadline: timeout.map(|secs| Instant::now() + Duration::from_secs(secs.into())),
                timeout: timeout.unwrap_or_default(),
            },
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn attach(&mut self, id: ClientId, link: Link, cols: u16, rows: u16, sid: SessionId, caps: Caps, plain: bool) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        let mut client = Client {
            id,
            link,
            stale: false,
            cols,
            rows,
            session: sid,
            last_session: None,
            prev: Buffer::empty(Rect::new(0, 0, cols, rows)),
            prev_links: vec![None; cols as usize * rows as usize],
            full_redraw: true,
            prefix: None,
            overlay: None,
            back_to_sessions: None,
            message: None,
            tabs: Vec::new(),
            agent_pill: None,
            drag: None,
            last_click: None,
            cursor: None,
            cursor_style: 0,
            any_motion: false,
            pending: Vec::new(),
            title: String::new(),
            caps,
            plain,
        };
        if self.config.mouse {
            client.pending.extend_from_slice(MOUSE_ON);
        }
        client.pending.extend_from_slice(&self.terminal_colors());
        if let Some(w) = self.config.warnings.first().filter(|_| !plain) {
            client.message = Some((w.clone(), Instant::now() + MESSAGE_TIME * 2));
        }
        self.clients.insert(id, client);
        self.adopt_client_size(id);
        self.dirty = true;
    }

    /// Escape sequences that tint the terminal's cursor and default
    /// background to match the theme. The background also colors the
    /// terminal's window padding, so the screen has no seam around its edge.
    fn terminal_colors(&self) -> Vec<u8> {
        use ratatui::style::Color::Rgb;
        let theme = &self.config.theme;
        let mut out = match (theme.own_palette, theme.cursor) {
            (true, Rgb(r, g, b)) => format!("\x1b]12;#{r:02x}{g:02x}{b:02x}\x07").into_bytes(),
            _ => b"\x1b]112\x07".to_vec(),
        };
        match (theme.own_palette, theme.bg) {
            (true, Rgb(r, g, b)) => out.extend_from_slice(format!("\x1b]11;#{r:02x}{g:02x}{b:02x}\x07").as_bytes()),
            _ => out.extend_from_slice(b"\x1b]111\x07"),
        }
        out
    }

    fn render_all(&mut self) {
        self.flush_layout();
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for cid in ids {
            let Some(c) = self.clients.get_mut(&cid) else { continue };
            // A client that still has frames queued is not keeping up (slow
            // link, suspended terminal). Skip it: its next frame is diffed
            // against the last one it actually received, so nothing is lost.
            if c.link.backlog() >= MAX_BACKLOG {
                c.stale = true;
                continue;
            }
            c.stale = false;
            let Some(bytes) = self.render_client(cid) else { continue };
            let Some(c) = self.clients.get_mut(&cid) else { continue };
            match c.link.send(S2C::Output(bytes)) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    c.full_redraw = true;
                    c.stale = true;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.clients.remove(&cid);
                }
            }
        }
    }

    fn drop_client(&mut self, cid: ClientId, message: String) {
        if let Some(c) = self.clients.remove(&cid) {
            c.link.send_exit(message, 0);
            if let Some(&other) = self.clients.iter().find(|(_, cl)| cl.session == c.session).map(|(id, _)| id) {
                self.adopt_client_size(other);
            }
        }
        self.dirty = true;
    }

    fn message(&mut self, cid: Option<ClientId>, text: impl Into<String>) {
        if let Some(c) = cid.and_then(|id| self.clients.get_mut(&id)) {
            c.message = Some((text.into(), Instant::now() + MESSAGE_TIME));
            self.dirty = true;
        }
    }

    // ===== sessions, windows, panes =========================================

    fn find_session(&self, target: &str) -> Option<SessionId> {
        if let Some(s) = self.sessions.iter().find(|s| s.name == target) {
            return Some(s.id);
        }
        let mut matches = self.sessions.iter().filter(|s| s.name.starts_with(target));
        match (matches.next(), matches.next()) {
            (Some(s), None) => Some(s.id),
            _ => None,
        }
    }

    fn session_name(&self, sid: SessionId) -> String {
        self.sessions.iter().find(|s| s.id == sid).map(|s| s.name.clone()).unwrap_or_default()
    }

    fn session_index(&self, sid: SessionId) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == sid)
    }

    fn create_session(
        &mut self,
        name: Option<String>,
        command: Vec<String>,
        cwd: String,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
    ) -> Result<SessionId, String> {
        let name = match name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
            Some(n) => {
                if !valid_name(&n) {
                    return Err(format!("bad session name {n:?}"));
                }
                if self.sessions.iter().any(|s| s.name == n) {
                    return Err(format!("a session named {n:?} already exists"));
                }
                n
            }
            None => (0..).map(|i| i.to_string()).find(|n| !self.sessions.iter().any(|s| &s.name == n)).unwrap(),
        };
        let sid = self.id();
        let used = self.bump();
        let (cols, rows) = if cols < 2 || rows < 2 { (80, 24) } else { (cols, rows) };
        self.sessions.push(Session {
            id: sid,
            name,
            windows: Vec::new(),
            active: 0,
            last: None,
            cols,
            rows,
            env,
            cwd: PathBuf::from(cwd),
            used,
            plain: false,
            scratch: None,
        });
        let command = (!command.is_empty()).then_some(command);
        match self.new_window(sid, command, None) {
            Ok(_) => {
                self.had_session = true;
                Ok(sid)
            }
            Err(e) => {
                self.sessions.retain(|s| s.id != sid);
                Err(e)
            }
        }
    }

    fn session_area(&self, sid: SessionId) -> Option<Rect> {
        let s = self.sessions.iter().find(|s| s.id == sid)?;
        Some(window_area(s.status(&self.config), s.cols, s.rows))
    }

    fn spawn_pane(
        &mut self,
        sid: SessionId,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
    ) -> Result<PaneId, String> {
        self.spawn_pane_with_history(sid, cols, rows, command, cwd, None)
    }

    fn spawn_pane_with_history(
        &mut self,
        sid: SessionId,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
        restored_history: Option<String>,
    ) -> Result<PaneId, String> {
        let id = self.id();
        let focus = self.bump();
        let session = self.sessions.iter().find(|s| s.id == sid).ok_or("no such session")?;
        let mut env = session.env.clone();
        let mut pane_history_id: Option<String> = None;
        let command = command.unwrap_or_else(|| {
            let shell = self
                .config
                .shell
                .clone()
                .or_else(|| session.env.iter().find(|(k, _)| k == "SHELL").map(|(_, v)| v.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/bin/sh".to_string());
            let mut argv = vec![shell];
            argv.extend(self.config.shell_args.iter().cloned());
            let shell_name = argv[0].rsplit('/').next().unwrap_or("").trim_start_matches('-');
            let supported_shell = matches!(shell_name, "bash" | "zsh" | "fish");
            if supported_shell && (self.config.prompt || self.config.shell_integration) {
                let want_history =
                    self.config.shell_integration && self.config.pane_history != crate::config::PaneHistory::Off;
                let history_id = if want_history {
                    restored_history
                        .filter(|h| crate::snapshot::valid_history_id(h))
                        .or_else(|| Some(crate::snapshot::new_history_id(id)))
                } else {
                    None
                };
                let history_file = history_id.as_deref().and_then(|hid| {
                    if matches!(shell_name, "bash" | "zsh") {
                        crate::snapshot::history_path(&self.socket, hid, true)
                    } else {
                        None
                    }
                });
                let dir = Path::new(&self.socket).with_extension("shell");
                if std::fs::create_dir_all(&dir).is_ok() {
                    let mut sgr = b"\\e[1".to_vec();
                    crate::render::push_color(&mut sgr, self.config.theme.accent, true, true);
                    sgr.push(b'm');
                    let sgr = String::from_utf8_lossy(&sgr);
                    let wrap_opts = crate::prompt::WrapOpts {
                        dir: &dir,
                        set_prompt: self.config.prompt,
                        sgr: &sgr,
                        mark: &self.config.prompt_mark,
                        history_file: history_file.as_deref(),
                        history_id: history_id.as_deref(),
                        history_mode: if self.config.shell_integration {
                            self.config.pane_history
                        } else {
                            crate::config::PaneHistory::Off
                        },
                        osc133: self.config.shell_integration,
                    };
                    crate::prompt::wrap(&mut argv, &mut env, &wrap_opts);
                }
                pane_history_id = history_id;
            }
            argv
        });
        let program = command[0].clone();
        let opts = SpawnOpts {
            cols,
            rows,
            command,
            cwd: cwd.or_else(|| Some(session.cwd.clone())),
            env: &env,
            term: &self.config.term,
            scrollback: self.config.scrollback,
            socket: Some(&self.socket),
        };
        let mut pane =
            Pane::spawn(id, opts, self.pty_tx.clone()).map_err(|e| format!("cannot start {program}: {e}"))?;
        pane.last_focus = focus;
        pane.history_id = pane_history_id;
        self.panes.insert(id, pane);
        Ok(id)
    }

    fn new_window(
        &mut self,
        sid: SessionId,
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
    ) -> Result<WindowId, String> {
        let area = self.session_area(sid).ok_or("no such session")?;
        // Start the program at the size the layout will give it, padding taken
        // off, as split does: a TUI that reads its size once would otherwise
        // draw past the visible pane until something else resized it.
        let size = pane_area(area, Pad::new(&self.config), 1);
        let pid = self.spawn_pane(sid, size.width, size.height, command, cwd)?;
        let wid = self.id();
        let session = self.sessions.iter_mut().find(|s| s.id == sid).ok_or("no such session")?;
        session.windows.push(Window {
            id: wid,
            name: None,
            layout: Node::Leaf(pid),
            active: pid,
            last: None,
            zoomed: false,
            sync: false,
            preset: None,
            bell: false,
        });
        if session.windows.len() == 1 {
            session.active = wid;
        } else {
            session.select(wid);
        }
        self.relayout(sid);
        Ok(wid)
    }

    /// Note that a session's panes need resizing. The work happens once,
    /// right before the next frame, however many changes pile up (dragging a
    /// border or a terminal window produces a burst of them).
    fn relayout(&mut self, sid: SessionId) {
        self.layout_pending.insert(sid);
        self.dirty = true;
    }

    fn flush_layout(&mut self) {
        for sid in std::mem::take(&mut self.layout_pending) {
            let Some(area) = self.session_area(sid) else { continue };
            let Some(session) = self.sessions.iter().find(|s| s.id == sid) else { continue };
            for w in &session.windows {
                for (pid, rect) in w.geometry(area, Pad::new(&self.config)).panes {
                    if let Some(p) = self.panes.get_mut(&pid) {
                        p.resize(rect.width, rect.height);
                    }
                }
            }
        }
    }

    /// A session is as large as the client that used it last.
    fn adopt_client_size(&mut self, cid: ClientId) {
        let Some(c) = self.clients.get(&cid) else { return };
        let (sid, cols, rows, plain) = (c.session, c.cols, c.rows, c.plain);
        let used = self.bump();
        let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        s.used = used;
        if s.cols != cols || s.rows != rows || s.plain != plain {
            s.cols = cols;
            s.rows = rows;
            s.plain = plain;
            self.relayout(sid);
        }
    }

    fn switch_client(&mut self, cid: ClientId, sid: SessionId) {
        if !self.sessions.iter().any(|s| s.id == sid) {
            return;
        }
        let Some(c) = self.clients.get_mut(&cid) else { return };
        if c.session != sid {
            c.last_session = Some(c.session);
            c.session = sid;
            c.drag = None;
        }
        self.acknowledge_active(sid);
        self.adopt_client_size(cid);
        self.dirty = true;
    }

    /// True if `pid` is currently visible and focused in any attached client.
    fn pane_is_focused(&self, pid: PaneId) -> bool {
        let Some((sid, wid)) = self.locate_pane(pid) else { return false };
        let active_in_session =
            self.sessions.iter().any(|s| s.id == sid && s.active == wid && s.window().active == pid);
        if !active_in_session {
            return false;
        }
        self.clients.is_empty() || self.clients.values().any(|c| c.session == sid)
    }

    /// Mark the active pane of `sid` as seen by the user.
    fn acknowledge_active(&mut self, sid: SessionId) {
        if let Some(pid) = self.active_pane(sid) {
            if let Some(p) = self.panes.get_mut(&pid) {
                p.note_focused();
            }
        }
    }

    fn remove_session(&mut self, sid: SessionId) {
        let Some(idx) = self.session_index(sid) else { return };
        let session = self.sessions.remove(idx);
        if let Some(scratch) = session.scratch {
            self.drop_pane(scratch);
        }
        for w in &session.windows {
            for pid in w.layout.panes() {
                self.drop_pane(pid);
            }
        }
        let affected: Vec<ClientId> = self.clients.values().filter(|c| c.session == sid).map(|c| c.id).collect();
        for cid in affected {
            match self.free_session(cid) {
                Some(next) => {
                    self.switch_client(cid, next);
                    if let Some(c) = self.clients.get_mut(&cid) {
                        c.last_session = None;
                        c.overlay = None;
                    }
                }
                None => self.drop_client(cid, "[exited]".into()),
            }
        }
        for c in self.clients.values_mut() {
            if c.last_session == Some(sid) {
                c.last_session = None;
            }
        }
        self.dirty = true;
    }

    /// Where client `cid` goes when its session ends: back to the session it
    /// came from, or else the most recently used one, but never to a session
    /// another client is showing. Moving there would let the next `exit`
    /// typed here end a session someone else is using (tmux calls this
    /// `detach-on-destroy no-detached`). `None` means the client detaches.
    fn free_session(&self, cid: ClientId) -> Option<SessionId> {
        let (current, previous) = self.clients.get(&cid).map(|c| (c.session, c.last_session))?;
        let free = |sid: SessionId| sid != current && !self.clients.values().any(|c| c.id != cid && c.session == sid);
        previous
            .filter(|&p| free(p) && self.sessions.iter().any(|s| s.id == p))
            .or_else(|| self.sessions.iter().filter(|s| free(s.id)).max_by_key(|s| s.used).map(|s| s.id))
    }

    /// Client `cid` closes session `sid`: it goes where [`Self::free_session`]
    /// says, and when that is nowhere, to a fresh session, which takes over
    /// the name if it was a number. Other clients showing `sid` move on, or
    /// detach, the same way.
    fn close_session(&mut self, cid: ClientId, sid: SessionId) {
        if self.free_session(cid).is_some() {
            self.remove_session(sid);
            return;
        }
        let Some(old) = self.sessions.iter().find(|s| s.id == sid) else { return };
        let (env, cwd, name) = (old.env.clone(), old.cwd.to_string_lossy().into_owned(), old.name.clone());
        let (cols, rows) = self.clients.get(&cid).map_or((80, 24), |c| (c.cols, c.rows));
        let fresh = match self.create_session(None, Vec::new(), cwd, env, cols, rows) {
            Ok(fresh) => fresh,
            Err(e) => {
                self.message(Some(cid), format!("cannot start a new session: {e}"));
                return;
            }
        };
        self.switch_client(cid, fresh);
        self.remove_session(sid);
        if name.parse::<u32>().is_ok() {
            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == fresh) {
                s.name = name;
            }
        }
        if let Some(c) = self.clients.get_mut(&cid) {
            c.last_session = None;
        }
    }

    fn remove_window(&mut self, sid: SessionId, wid: WindowId) {
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        let Some(idx) = session.windows.iter().position(|w| w.id == wid) else { return };
        let window = session.windows.remove(idx);
        let empty = session.windows.is_empty();
        for pid in window.layout.panes() {
            self.drop_pane(pid);
        }
        if empty {
            self.remove_session(sid);
            return;
        }
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        if session.last == Some(wid) {
            session.last = None;
        }
        if session.active == wid {
            let next = session
                .last
                .filter(|l| session.windows.iter().any(|w| w.id == *l))
                .unwrap_or_else(|| session.windows[idx.min(session.windows.len() - 1)].id);
            session.active = next;
            session.last = None;
            session.window_mut().bell = false;
        }
        self.dirty = true;
    }

    fn locate_pane(&self, pid: PaneId) -> Option<(SessionId, WindowId)> {
        for s in &self.sessions {
            for w in &s.windows {
                if w.layout.contains(pid) {
                    return Some((s.id, w.id));
                }
            }
        }
        None
    }

    fn drop_pane(&mut self, pid: PaneId) {
        if let Some(pane) = self.panes.remove(&pid) {
            if !self.snap.terminating() {
                if let Some(ref hid) = pane.history_id {
                    self.note_dropped_history(hid.clone());
                }
            }
        }
    }

    fn close_pane(&mut self, pid: PaneId) {
        // Clear any floating popup overlay or session scratchpad referencing this pane.
        for c in self.clients.values_mut() {
            if matches!(c.overlay, Some(Overlay::Popup { pane, .. }) if pane == pid) {
                c.overlay = None;
                self.dirty = true;
            }
        }
        for s in &mut self.sessions {
            if s.scratch == Some(pid) {
                s.scratch = None;
                self.drop_pane(pid);
                self.dirty = true;
                return;
            }
        }
        let Some((sid, wid)) = self.locate_pane(pid) else {
            self.drop_pane(pid);
            return;
        };
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        let Some(window) = session.windows.iter_mut().find(|w| w.id == wid) else { return };
        if matches!(window.layout, Node::Leaf(id) if id == pid) {
            self.remove_window(sid, wid);
            return;
        }
        window.layout.remove(pid);
        window.zoomed = false;
        if window.last == Some(pid) {
            window.last = None;
        }
        if window.active == pid {
            let panes = window.layout.panes();
            let next = window
                .last
                .filter(|l| panes.contains(l))
                .or_else(|| panes.iter().copied().max_by_key(|p| self.panes.get(p).map(|p| p.last_focus).unwrap_or(0)))
                .unwrap_or(panes[0]);
            window.active = next;
            window.last = None;
        }
        self.drop_pane(pid);
        self.relayout(sid);
    }

    fn focus_pane(&mut self, sid: SessionId, pid: PaneId) {
        let stamp = self.bump();
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        let window = session.window_mut();
        if !window.layout.contains(pid) {
            return;
        }
        let was_zoomed = window.zoomed;
        let prev = if window.active != pid {
            let old = window.active;
            window.last = Some(old);
            window.active = pid;
            window.zoomed = false;
            Some(old)
        } else {
            None
        };
        if let Some(old) = prev {
            if let Some(p) = self.panes.get(&old) {
                p.send_focus(false);
            }
        }
        if let Some(p) = self.panes.get_mut(&pid) {
            p.last_focus = stamp;
            p.note_focused();
            if prev.is_some() {
                p.send_focus(true);
            }
        }
        if was_zoomed && !self.sessions.iter().any(|s| s.id == sid && s.window().zoomed) {
            self.relayout(sid);
        }
        self.dirty = true;
    }

    /// Move the active pane of `src_sid` into window `(dest_sid, dest_wid)`.
    fn join_pane_into(&mut self, cid: ClientId, src_sid: SessionId, dest_sid: SessionId, dest_wid: WindowId) {
        let Some(src_s) = self.sessions.iter().find(|s| s.id == src_sid) else { return };
        let src_wid = src_s.active;
        if src_sid == dest_sid && src_wid == dest_wid {
            return;
        }
        let pid = src_s.window().active;
        // Remove `pid` from its source window without killing the pane.
        let mut drop_src_window = false;
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == src_sid) {
            if let Some(w) = s.windows.iter_mut().find(|w| w.id == src_wid) {
                if matches!(w.layout, Node::Leaf(id) if id == pid) {
                    drop_src_window = true;
                } else {
                    w.layout.remove(pid);
                    w.zoomed = false;
                    if w.last == Some(pid) {
                        w.last = None;
                    }
                    if w.active == pid {
                        let panes = w.layout.panes();
                        w.active = panes[0];
                        w.last = None;
                    }
                }
            }
            if drop_src_window {
                s.windows.retain(|w| w.id != src_wid);
                if s.last == Some(src_wid) {
                    s.last = None;
                }
                if s.active == src_wid {
                    if let Some(first) = s.windows.first() {
                        s.active = first.id;
                    }
                }
            }
        }
        // Insert `pid` into the destination window.
        if let Some(dest_s) = self.sessions.iter_mut().find(|s| s.id == dest_sid) {
            if let Some(dest_w) = dest_s.windows.iter_mut().find(|w| w.id == dest_wid) {
                let target_active = dest_w.active;
                dest_w.layout.split(target_active, Axis::Horizontal, pid);
                dest_w.zoomed = false;
                dest_w.preset = None;
                dest_w.last = Some(target_active);
                dest_w.active = pid;
            }
            dest_s.select(dest_wid);
        }
        self.switch_client(cid, dest_sid);
        // If source session became empty, remove it.
        if self.sessions.iter().any(|s| s.id == src_sid && s.windows.is_empty()) {
            self.remove_session(src_sid);
        } else {
            self.relayout(src_sid);
        }
        self.relayout(dest_sid);
    }

    fn active_pane(&self, sid: SessionId) -> Option<PaneId> {
        self.sessions.iter().find(|s| s.id == sid).map(|s| s.window().active)
    }

    /// The panes that receive typed input: the active one, or all of the
    /// window when input is synchronized.
    fn input_targets(&self, sid: SessionId) -> Vec<PaneId> {
        let Some(s) = self.sessions.iter().find(|s| s.id == sid) else { return Vec::new() };
        let w = s.window();
        if w.sync {
            w.layout.panes()
        } else {
            vec![w.active]
        }
    }

    fn split_pane(
        &mut self,
        sid: SessionId,
        wid: WindowId,
        target: PaneId,
        axis: Option<Axis>,
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
    ) -> Result<PaneId, String> {
        let area = self.session_area(sid).ok_or("no such session")?;
        let session = self.sessions.iter().find(|s| s.id == sid).ok_or("no such session")?;
        let window = session.windows.iter().find(|w| w.id == wid).ok_or("no such window")?;
        let pad = Pad::new(&self.config);
        let rect = window.layout.geometry(window.layout_area(area, pad)).rect_of(target).unwrap_or(area);
        let axis = axis.unwrap_or(if rect.width as u32 >= rect.height as u32 * 5 / 2 {
            Axis::Horizontal
        } else {
            Axis::Vertical
        });
        let fits = match axis {
            Axis::Horizontal => rect.width >= 5,
            Axis::Vertical => rect.height >= 3,
        };
        if !fits {
            return Err("pane too small to split".into());
        }
        let mut preview = window.layout.clone();
        preview.split(target, axis, PaneId::MAX);
        let size = preview.geometry(pane_area(area, pad, 2)).rect_of(PaneId::MAX).unwrap_or(rect);
        let cwd =
            cwd.or_else(|| if self.config.inherit_cwd { self.panes.get(&target).and_then(|p| p.cwd()) } else { None });
        let pid = self.spawn_pane(sid, size.width, size.height, command, cwd)?;
        let session = self.sessions.iter_mut().find(|s| s.id == sid).ok_or("no such session")?;
        let window = session.windows.iter_mut().find(|w| w.id == wid).ok_or("no such window")?;
        window.layout.split(target, axis, pid);
        window.zoomed = false;
        window.preset = None;
        window.last = Some(target);
        window.active = pid;
        self.relayout(sid);
        Ok(pid)
    }

    fn split(&mut self, cid: Option<ClientId>, sid: SessionId, axis: Option<Axis>) {
        let Some(area) = self.session_area(sid) else { return };
        let Some(session) = self.sessions.iter().find(|s| s.id == sid) else { return };
        let window = session.window();
        let active = window.active;
        let pad = Pad::new(&self.config);
        let rect = window.layout.geometry(window.layout_area(area, pad)).rect_of(active).unwrap_or(area);
        // Terminal cells are roughly twice as tall as wide.
        let axis = axis.unwrap_or(if rect.width as u32 >= rect.height as u32 * 5 / 2 {
            Axis::Horizontal
        } else {
            Axis::Vertical
        });
        let fits = match axis {
            Axis::Horizontal => rect.width >= 5,
            Axis::Vertical => rect.height >= 3,
        };
        if !fits {
            self.message(cid, "pane too small to split");
            return;
        }
        // Work out the size the new pane will have, so its program starts
        // at the right size instead of being resized a moment later.
        let mut preview = window.layout.clone();
        preview.split(active, axis, PaneId::MAX);
        let size = preview.geometry(pane_area(area, pad, 2)).rect_of(PaneId::MAX).unwrap_or(rect);
        let cwd = if self.config.inherit_cwd { self.panes.get(&active).and_then(|p| p.cwd()) } else { None };
        let pid = match self.spawn_pane(sid, size.width, size.height, None, cwd) {
            Ok(pid) => pid,
            Err(e) => {
                self.message(cid, e);
                return;
            }
        };
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        let window = session.window_mut();
        window.layout.split(active, axis, pid);
        window.zoomed = false;
        window.preset = None;
        window.last = Some(active);
        window.active = pid;
        self.relayout(sid);
    }

    // ===== clipboard ========================================================

    fn set_clipboard(&mut self, text: String, cid: Option<ClientId>) {
        if text.is_empty() {
            return;
        }
        // OSC 52 asks each client's terminal to fill the system clipboard,
        // which also works over SSH.
        if text.len() <= 1_000_000 {
            let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            let osc = format!("\x1b]52;c;{encoded}\x07");
            for c in self.clients.values_mut() {
                c.pending.extend_from_slice(osc.as_bytes());
            }
        }
        if let Some(cmd) = self.config.copy_command.clone().or_else(|| self.auto_copy_command.clone()) {
            run_copy_command(cmd, text.clone());
        }
        let lines = text.lines().count();
        let what = if lines > 1 { format!("{lines} lines") } else { format!("{} characters", text.chars().count()) };
        self.paste_buffer = text;
        self.message(cid, format!("copied {what}"));
        self.dirty = true;
    }

    fn notify(&mut self, pid: PaneId, title: Option<String>, body: String) {
        let Some((sid, wid)) = self.locate_pane(pid) else { return };
        let is_focused = self.pane_is_focused(pid);
        let text = match title {
            Some(t) if !body.is_empty() => format!("{t}: {body}"),
            Some(t) => t,
            None => body,
        };
        if !is_focused {
            if let Some(p) = self.panes.get_mut(&pid) {
                if p.agent.is_some() && !p.status_explicit {
                    let note = (!text.is_empty()).then(|| text.clone());
                    p.set_status(Some(crate::status::ProgramStatus::Blocked), note, false);
                } else {
                    p.attention = true;
                    if !text.is_empty() {
                        p.status_note = Some(text.clone());
                    }
                }
            }
            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                if s.active != wid {
                    if let Some(w) = s.windows.iter_mut().find(|w| w.id == wid) {
                        w.bell = true;
                    }
                }
            }
        }
        if !text.is_empty() {
            let osc = format!("\x1b]9;{text}\x07");
            for c in self.clients.values_mut().filter(|c| c.session == sid) {
                c.pending.extend_from_slice(osc.as_bytes());
                if !is_focused {
                    c.message = Some((text.clone(), Instant::now() + MESSAGE_TIME * 2));
                }
            }
        }
    }

    fn jump_to_attention(&mut self, cid: Option<ClientId>, current_sid: SessionId) {
        // Prefer panes needing immediate attention (blocked, error, bell) first,
        // then finished agent panes (`Done`).
        let mut best: Option<(u8, SessionId, WindowId, PaneId)> = None;
        for s in &self.sessions {
            for w in &s.windows {
                for pid in w.layout.panes() {
                    let is_current = s.id == current_sid && s.active == w.id && w.active == pid;
                    if is_current {
                        continue;
                    }
                    let Some(p) = self.panes.get(&pid) else { continue };
                    let score = if p.program_status == Some(crate::status::ProgramStatus::Blocked) {
                        4
                    } else if p.program_status == Some(crate::status::ProgramStatus::Error) {
                        3
                    } else if p.attention || w.bell {
                        2
                    } else if p.program_status == Some(crate::status::ProgramStatus::Done) {
                        1
                    } else {
                        0
                    };
                    if score > 0 && best.is_none_or(|(b, ..)| score > b) {
                        best = Some((score, s.id, w.id, pid));
                    }
                }
            }
        }
        let Some((_, sid, wid, pid)) = best else {
            self.message(cid, "no panes need attention");
            return;
        };
        if let Some(cid) = cid {
            self.switch_client(cid, sid);
        }
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
            s.select(wid);
        }
        self.focus_pane(sid, pid);
        self.dirty = true;
    }

    fn open_popup(
        &mut self,
        cid: ClientId,
        sid: SessionId,
        title: String,
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
        keep_alive: bool,
    ) -> Result<(), String> {
        let Some((cols, rows)) = self.clients.get(&cid).map(|c| (c.cols, c.rows)) else {
            return Err("no client".into());
        };
        let inner = crate::render::popup_inner_rect(cols, rows);
        let pid = self.spawn_pane(sid, inner.width, inner.height, command, cwd)?;
        if keep_alive {
            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                s.scratch = Some(pid);
            }
        }
        let old = self.clients.get_mut(&cid).and_then(|c| {
            let prev = c.overlay.take();
            c.overlay = Some(Overlay::Popup { pane: pid, title, keep_alive });
            c.prefix = None;
            match prev {
                Some(Overlay::Popup { pane: old, keep_alive: false, .. }) => Some(old),
                _ => None,
            }
        });
        if let Some(old) = old {
            self.drop_pane(old);
        }
        self.dirty = true;
        Ok(())
    }

    fn toggle_popup(&mut self, cid: ClientId, sid: SessionId) {
        let existing = self.clients.get(&cid).and_then(|c| match &c.overlay {
            Some(Overlay::Popup { pane, keep_alive, .. }) => Some((*pane, *keep_alive)),
            _ => None,
        });
        if let Some((pid, keep_alive)) = existing {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.overlay = None;
                c.prefix = None;
            }
            if !keep_alive {
                self.drop_pane(pid);
            }
            self.dirty = true;
            return;
        }
        let existing_scratch = self
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .and_then(|s| s.scratch)
            .filter(|pid| self.panes.contains_key(pid));
        if let Some(pid) = existing_scratch {
            if let Some(c) = self.clients.get_mut(&cid) {
                let inner = crate::render::popup_inner_rect(c.cols, c.rows);
                if let Some(p) = self.panes.get_mut(&pid) {
                    p.resize(inner.width, inner.height);
                }
                c.overlay = Some(Overlay::Popup { pane: pid, title: "Scratchpad".into(), keep_alive: true });
                c.prefix = None;
            }
            self.dirty = true;
            return;
        }
        let cwd = if self.config.inherit_cwd {
            self.active_pane(sid).and_then(|p| self.panes.get(&p)).and_then(|p| p.cwd())
        } else {
            None
        };
        if let Err(e) = self.open_popup(cid, sid, "Scratchpad".into(), None, cwd, true) {
            self.message(Some(cid), e);
        }
    }

    fn popup_key(&mut self, cid: ClientId, sid: SessionId, pid: PaneId, keep_alive: bool, key: Key) {
        let now = Instant::now();
        let armed = self.clients.get_mut(&cid).and_then(|c| c.prefix.take());
        if armed.is_some() {
            if key.code == KeyCode::Esc && key.mods == 0 {
                return;
            }
            if key == self.config.prefix {
                if let Some(p) = self.panes.get_mut(&pid) {
                    p.send_key(self.config.prefix);
                }
                return;
            }
            match keys::lookup(&self.config.prefix_table, key).cloned() {
                Some(Action::TogglePopup) => {
                    self.toggle_popup(cid, sid);
                    return;
                }
                Some(Action::KillPane) => {
                    if let Some(c) = self.clients.get_mut(&cid) {
                        c.overlay = None;
                    }
                    if keep_alive {
                        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                            if s.scratch == Some(pid) {
                                s.scratch = None;
                            }
                        }
                    }
                    self.drop_pane(pid);
                    return;
                }
                Some(Action::Detach) => {
                    self.drop_client(cid, "[detached]".into());
                    return;
                }
                _ => return,
            }
        }
        if key == self.config.prefix {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.prefix = Some(Prefix { since: now, repeat_until: None, shown: false });
            }
            return;
        }
        if key.mods & SUPER != 0 {
            return;
        }
        if let Some(p) = self.panes.get_mut(&pid) {
            p.send_key(key);
        }
    }

    fn bell(&mut self, pid: PaneId) {
        let Some((sid, wid)) = self.locate_pane(pid) else { return };
        let is_focused = self.pane_is_focused(pid);
        if !is_focused {
            if let Some(p) = self.panes.get_mut(&pid) {
                if p.agent.is_some()
                    && !p.status_explicit
                    && !matches!(
                        p.program_status,
                        Some(crate::status::ProgramStatus::Blocked | crate::status::ProgramStatus::Error)
                    )
                {
                    p.set_status(Some(crate::status::ProgramStatus::Blocked), None, false);
                }
            }
        }
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
        if session.active != wid {
            if let Some(w) = session.windows.iter_mut().find(|w| w.id == wid) {
                w.bell = true;
            }
        }
        for c in self.clients.values_mut().filter(|c| c.session == sid) {
            c.pending.push(0x07);
        }
    }

    // ===== input ============================================================

    fn on_key(&mut self, cid: ClientId, key: Key) {
        let now = Instant::now();
        self.adopt_client_size(cid);
        let Some(client) = self.clients.get_mut(&cid) else { return };
        let sid = client.session;
        self.dirty = true;

        if client.plain {
            // The program around this client owns the keys; nerdmux only
            // keeps the session alive.
            // Copy mode, if a normal client left it on, has no keys here.
            for pid in self.input_targets(sid) {
                if let Some(p) = self.panes.get_mut(&pid) {
                    p.exit_copy();
                    p.send_key(key);
                }
            }
            return;
        }

        if let Some(Overlay::Popup { pane, keep_alive, .. }) = client.overlay {
            self.popup_key(cid, sid, pane, keep_alive, key);
            return;
        }
        if client.overlay.is_some() {
            self.overlay_key(cid, key);
            return;
        }

        if let Some(prefix) = client.prefix.take() {
            let repeating = prefix.repeat_until.is_some();
            let expired = prefix.repeat_until.is_some_and(|t| now >= t);
            if !expired {
                // Escape cancels a pending prefix. During a repeat there is
                // nothing pending, so it belongs to the program in the pane.
                if key.code == KeyCode::Esc && key.mods == 0 && !repeating {
                    return;
                }
                if key == self.config.prefix && !repeating {
                    self.run_action(Some(cid), sid, Action::SendPrefix);
                    return;
                }
                let bound = keys::lookup(&self.config.prefix_table, key).cloned();
                // While repeating, only repeatable actions count; anything
                // else is ordinary typing again (so `prefix H H x` resizes
                // twice and then types an x rather than closing the pane).
                match bound.filter(|a| !repeating || a.repeatable()) {
                    Some(action) => {
                        let repeat = action.repeatable();
                        self.run_action(Some(cid), sid, action);
                        if repeat {
                            let until = Instant::now() + self.config.repeat_time;
                            if let Some(c) = self.clients.get_mut(&cid) {
                                c.prefix = Some(Prefix { since: now, repeat_until: Some(until), shown: false });
                            }
                        }
                        return;
                    }
                    None if !repeating => {
                        self.message(Some(cid), format!("{} is not bound; ? lists keys", keys::key_label(key)));
                        return;
                    }
                    // A key outside the repeat set ends the repeat and is
                    // handled like any other key.
                    None => {}
                }
            }
        }

        if key == self.config.prefix {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.prefix = Some(Prefix { since: now, repeat_until: None, shown: false });
            }
            return;
        }

        if let Some(action) = keys::lookup(&self.config.direct_table, key).cloned() {
            self.run_action(Some(cid), sid, action);
            return;
        }

        // Programs in panes have no notion of Super; an unbound Super chord
        // must not arrive there as a plain letter.
        if key.mods & SUPER != 0 {
            return;
        }
        let Some(active) = self.active_pane(sid) else { return };
        if self.panes.get(&active).is_some_and(|p| p.in_copy_mode()) {
            self.copy_key(cid, active, key);
            return;
        }
        for pid in self.input_targets(sid) {
            if let Some(p) = self.panes.get_mut(&pid) {
                if !p.in_copy_mode() {
                    p.send_key(key);
                }
            }
        }
    }

    fn on_paste(&mut self, cid: ClientId, text: String) {
        let Some(client) = self.clients.get_mut(&cid) else { return };
        let sid = client.session;
        self.dirty = true;
        match client.overlay.as_mut() {
            Some(Overlay::Prompt(p)) => {
                p.input.insert_str(text.lines().next().unwrap_or(""));
                return;
            }
            Some(Overlay::Picker(p)) => {
                // In the session manager a paste starts a filter, so it shows.
                p.filtering = true;
                p.query.insert_str(text.lines().next().unwrap_or(""));
                p.refilter();
                return;
            }
            Some(Overlay::Settings(panel)) => {
                let line = text.lines().next().unwrap_or("");
                match &mut panel.mode {
                    settings::Mode::Edit(input) => input.insert_str(line),
                    settings::Mode::Browse => {
                        panel.query.insert_str(line);
                        panel.select_best(&self.config);
                    }
                    settings::Mode::Capture => {}
                }
                return;
            }
            Some(Overlay::Popup { pane, .. }) => {
                let pid = *pane;
                if let Some(p) = self.panes.get_mut(&pid) {
                    p.send_paste(&text);
                }
                return;
            }
            Some(_) => return,
            None => {}
        }
        for pid in self.input_targets(sid) {
            if let Some(p) = self.panes.get_mut(&pid) {
                if !p.in_copy_mode() {
                    p.send_paste(&text);
                }
            }
        }
    }

    /// Keys while a pane is in copy mode. They follow ordinary editors:
    /// arrows and Home/End/PgUp/PgDn move, Shift selects, Ctrl+C copies.
    fn copy_key(&mut self, cid: ClientId, pid: PaneId, key: Key) {
        use KeyCode::*;
        let Some(pane) = self.panes.get_mut(&pid) else { return };
        if key.mods & (ALT | SUPER) != 0 {
            return;
        }
        let page = pane.rows.max(2) as i32;
        let shift = key.mods & SHIFT != 0;
        let ctrl = key.mods & CTRL != 0;

        // Ctrl+Up/Down scroll the view without moving the cursor.
        if ctrl && !shift && matches!(key.code, Up | Down) {
            pane.scroll(if key.code == Up { 1 } else { -1 });
            return;
        }
        enum Move {
            Step(ViMotion),
            Page(i32),
            Top,
            Bottom,
        }
        let movement = match key.code {
            Left if ctrl => Some(Move::Step(ViMotion::SemanticLeft)),
            Right if ctrl => Some(Move::Step(ViMotion::SemanticRight)),
            Left => Some(Move::Step(ViMotion::Left)),
            Right => Some(Move::Step(ViMotion::Right)),
            Up => Some(Move::Step(ViMotion::Up)),
            Down => Some(Move::Step(ViMotion::Down)),
            Home if ctrl => Some(Move::Top),
            End if ctrl => Some(Move::Bottom),
            Home => Some(Move::Step(ViMotion::First)),
            End => Some(Move::Step(ViMotion::Last)),
            PageUp if !ctrl => Some(Move::Page(page)),
            PageDown if !ctrl => Some(Move::Page(-page)),
            _ => None,
        };
        if let Some(movement) = movement {
            // As in any editor: moving with Shift held selects, moving
            // without it lets go of the selection.
            if shift {
                pane.begin_selection();
            } else {
                pane.clear_selection();
            }
            match movement {
                Move::Step(m) => pane.motion(m),
                Move::Page(lines) => pane.copy_scroll(lines),
                Move::Top => pane.copy_goto_top(),
                Move::Bottom => pane.copy_goto_bottom(),
            }
            return;
        }

        match key.code {
            Esc => {
                if pane.has_selection() {
                    pane.clear_selection();
                } else {
                    pane.exit_copy();
                }
            }
            Enter | Char('c') if key.code == Enter || ctrl => {
                let text = pane.selection_text();
                pane.exit_copy();
                if let Some(t) = text {
                    self.set_clipboard(t, Some(cid));
                }
            }
            PageUp if ctrl => {
                pane.copy_prev_prompt();
            }
            PageDown if ctrl => {
                pane.copy_next_prompt();
            }
            Char('[') if !ctrl => {
                pane.copy_prev_prompt();
            }
            Char(']') if !ctrl => {
                pane.copy_next_prompt();
            }
            Char('a') if ctrl => pane.select_all(),
            Char('l') if ctrl => pane.toggle_selection(SelectionType::Lines),
            Char('r') if ctrl => pane.toggle_selection(SelectionType::Block),
            Char('f') if ctrl => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.overlay = Some(Overlay::Prompt(Prompt::new(
                        "Find in scrollback",
                        "",
                        PromptKind::Search { pane: pid, forward: false },
                    )));
                }
            }
            F(3) | Char('g') if key.code == F(3) || ctrl => {
                // F3 continues towards older output, Shift+F3 comes back.
                let searching = pane.copy.as_ref().is_some_and(|c| c.search.is_some());
                if !searching {
                    self.message(Some(cid), "nothing to find yet; press Ctrl+f first");
                } else if !pane.search_next(shift) {
                    self.message(Some(cid), "no more matches");
                }
            }
            _ => {}
        }
    }

    fn overlay_key(&mut self, cid: ClientId, key: Key) {
        use KeyCode::*;
        let Some(client) = self.clients.get_mut(&cid) else { return };
        let Some(mut overlay) = client.overlay.take() else { return };
        let sid = client.session;
        let ctrl = key.mods == CTRL;
        let plain = key.mods == 0;
        let cancel = (key.code == Esc && plain) || (ctrl && matches!(key.code, Char('c') | Char('g')));
        let mut keep = true;
        let mut chosen: Option<Target> = None;
        let mut submitted: Option<(PromptKind, String)> = None;
        let mut confirmed: Option<Kill> = None;
        let mut pane_number: Option<usize> = None;

        let mut arrange: Option<Action> = None;
        let mut replay = false;
        // A session manager command: the key and the selected session.
        let mut manage: Option<(char, Option<SessionId>)> = None;
        // Saved sessions to bring back, or the restore picker was dismissed.
        let mut restore: Option<Vec<usize>> = None;
        let mut restore_dismissed = false;

        match &mut overlay {
            Overlay::Help { scroll } => match key.code {
                _ if cancel => keep = false,
                Char('q') | Enter => keep = false,
                Down => *scroll = scroll.saturating_add(1),
                Up => *scroll = scroll.saturating_sub(1),
                Char(' ') | PageDown => *scroll = scroll.saturating_add(15),
                PageUp => *scroll = scroll.saturating_sub(15),
                Home => *scroll = 0,
                End => *scroll = u16::MAX,
                _ => {}
            },
            Overlay::Picker(p) if p.manage && p.filtering && cancel => {
                p.filtering = false;
                p.query.clear();
                p.refilter();
            }
            Overlay::Picker(p) if p.manage && !p.filtering && ctrl && key.code == Char('f') => {
                p.filtering = true;
            }
            Overlay::Picker(p) if p.manage && !p.filtering && matches!(key.code, Char(_)) && plain => {
                let Char(ch) = key.code else { unreachable!() };
                let selected = match p.current().map(|i| &i.target) {
                    Some(Target::Session(s)) => Some(*s),
                    _ => None,
                };
                match ch {
                    '/' => p.filtering = true,
                    'j' => p.move_by(1),
                    'k' => p.move_by(-1),
                    'q' => keep = false,
                    'n' | 'r' | 'x' => {
                        manage = Some((ch, selected));
                        keep = false;
                    }
                    _ => {}
                }
            }
            Overlay::Picker(p) => match key.code {
                _ if cancel => keep = false,
                Enter => {
                    chosen = p.current().map(|i| i.target.clone());
                    keep = false;
                }
                Up | BackTab => p.move_by(-1),
                Down | Tab => p.move_by(1),
                PageUp => p.move_by(-10),
                PageDown => p.move_by(10),
                _ => {
                    if p.query.handle_key(key) == TextEdit::Changed {
                        p.refilter();
                    }
                }
            },
            Overlay::Prompt(p) => match key.code {
                _ if cancel => keep = false,
                Enter => {
                    submitted = Some((p.kind.clone(), p.input.text.clone()));
                    keep = false;
                }
                _ => {
                    p.input.handle_key(key);
                }
            },
            Overlay::Settings(panel) => keep = self.settings_key(cid, panel, key),
            Overlay::Confirm(c) => {
                if matches!(key.code, Char('y') | Char('Y') | Enter) && plain {
                    confirmed = Some(c.then.clone());
                }
                keep = false;
            }
            Overlay::Restore(r) => match key.code {
                _ if cancel => {
                    keep = false;
                    restore_dismissed = true;
                }
                Up => r.selected = r.selected.saturating_sub(1),
                Down => r.selected = (r.selected + 1).min(r.items.len().saturating_sub(1)),
                Char(' ') if plain => {
                    if let Some(item) = r.items.get_mut(r.selected) {
                        item.checked = !item.checked;
                    }
                }
                Enter => {
                    restore = Some(r.items.iter().filter(|i| i.checked).map(|i| i.index).collect());
                    keep = false;
                }
                _ => {}
            },
            Overlay::PaneNumbers => {
                if let Char(d @ '0'..='9') = key.code {
                    pane_number = Some(d as usize - '0' as usize);
                }
                keep = false;
            }
            Overlay::Arrange => {
                let dir = match key.code {
                    Left => Some(Direction::Left),
                    Right => Some(Direction::Right),
                    Up => Some(Direction::Up),
                    Down => Some(Direction::Down),
                    _ => None,
                };
                let sideways = matches!(dir, Some(Direction::Left | Direction::Right));
                match (dir, key.mods) {
                    (Some(d), 0) => arrange = Some(Action::Resize(d, if sideways { 2 } else { 1 })),
                    (Some(d), SHIFT) => arrange = Some(Action::Resize(d, if sideways { 8 } else { 4 })),
                    (Some(d), CTRL) => arrange = Some(Action::Swap(d)),
                    (None, 0) if matches!(key.code, Enter | Esc) => keep = false,
                    // Anything else ends the mode and is then handled as usual.
                    _ => {
                        keep = false;
                        replay = true;
                    }
                }
            }
            Overlay::Popup { .. } => {}
            Overlay::Hints(hints) => {
                if cancel {
                    keep = false;
                } else if key.code == Backspace && plain {
                    hints.typed.pop();
                } else if let Char(c) = key.code {
                    if plain && c.is_ascii_alphabetic() {
                        hints.typed.push(c.to_ascii_lowercase());
                        if let Some(item) = hints.items.iter().find(|i| i.key == hints.typed) {
                            let text = item.text.clone();
                            self.set_clipboard(text, Some(cid));
                            keep = false;
                        } else if !hints.items.iter().any(|i| i.key.starts_with(&hints.typed)) {
                            keep = false;
                        }
                    } else {
                        keep = false;
                    }
                } else {
                    keep = false;
                }
            }
        }
        if keep {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.overlay = Some(overlay);
            }
            if let Some(action) = arrange {
                self.run_action(Some(cid), sid, action);
            }
            return;
        }
        if replay {
            self.on_key(cid, key);
            return;
        }

        if let Some(target) = chosen {
            match target {
                Target::Session(s) => self.switch_client(cid, s),
                Target::Window(s, w) => {
                    self.switch_client(cid, s);
                    if let Some(session) = self.sessions.iter_mut().find(|x| x.id == s) {
                        session.select(w);
                    }
                    self.acknowledge_active(s);
                }
                Target::Pane(s, w, p) => {
                    self.switch_client(cid, s);
                    if let Some(session) = self.sessions.iter_mut().find(|x| x.id == s) {
                        session.select(w);
                    }
                    self.focus_pane(s, p);
                }
                Target::JoinPane(dest_s, dest_w) => {
                    self.join_pane_into(cid, sid, dest_s, dest_w);
                }
                Target::Action(a) => self.run_action(Some(cid), sid, a),
            }
        }
        if let Some((kind, text)) = submitted {
            self.prompt_done(cid, sid, kind, text);
        }
        if let Some(pending) = confirmed {
            match pending {
                Kill::Pane(p) => self.close_pane(p),
                Kill::Window(s, w) => self.remove_window(s, w),
                Kill::Session(s) => self.close_session(cid, s),
            }
        }
        if let Some(n) = pane_number {
            let panes =
                self.sessions.iter().find(|s| s.id == sid).map(|s| s.window().layout.panes()).unwrap_or_default();
            let index = if n == 0 { 9 } else { n - 1 };
            if let Some(pid) = panes.get(index) {
                self.focus_pane(sid, *pid);
            }
        }
        if let Some((command, target)) = manage {
            self.session_command(cid, sid, command, target);
        }
        match restore {
            Some(picks) if !picks.is_empty() => self.restore_sessions(cid, picks),
            Some(_) => self.restore_dismissed(),
            None if restore_dismissed => self.restore_dismissed(),
            None => {}
        }
        // A prompt or confirmation that came from the session manager has
        // closed: go back to the manager.
        let Some(c) = self.clients.get_mut(&cid) else { return };
        if let (Some(selected), None) = (c.back_to_sessions, &c.overlay) {
            c.back_to_sessions = None;
            let sid = c.session;
            self.run_action(Some(cid), sid, Action::Sessions);
            if let Some(Overlay::Picker(p)) = self.clients.get_mut(&cid).and_then(|c| c.overlay.as_mut()) {
                if let Some(i) = p.items.iter().position(|i| i.target == Target::Session(selected)) {
                    p.selected = i;
                }
            }
        }
    }

    /// `n`, `r` or `x` pressed in the session manager.
    fn session_command(&mut self, cid: ClientId, sid: SessionId, command: char, target: Option<SessionId>) {
        let name =
            |server: &Server| target.and_then(|t| server.sessions.iter().find(|s| s.id == t)).map(|s| s.name.clone());
        let overlay = match (command, target) {
            // The new session takes over the client, so there is nothing to go back to.
            ('n', _) => {
                self.run_action(Some(cid), sid, Action::NewSession);
                return;
            }
            ('r', Some(t)) => Overlay::Prompt(Prompt::new(
                "Rename session",
                name(self).unwrap_or_default(),
                PromptKind::RenameSession(t),
            )),
            ('x', Some(t)) => Overlay::Confirm(Confirm {
                text: format!("Kill session {} and everything running in it?", name(self).unwrap_or_default()),
                then: Kill::Session(t),
            }),
            _ => return,
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.overlay = Some(overlay);
            c.back_to_sessions = target;
        }
    }

    fn prompt_done(&mut self, cid: ClientId, sid: SessionId, kind: PromptKind, text: String) {
        let text = text.trim().to_string();
        match kind {
            PromptKind::RenameWindow => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                    // An empty name goes back to following the running program.
                    s.window_mut().name = (!text.is_empty()).then_some(text);
                }
            }
            PromptKind::RenameSession(target) => {
                if text.is_empty() {
                    return;
                }
                if !valid_name(&text) {
                    self.message(Some(cid), "that name is too long");
                } else if self.sessions.iter().any(|s| s.name == text && s.id != target) {
                    self.message(Some(cid), format!("a session named {text:?} already exists"));
                } else if let Some(s) = self.sessions.iter_mut().find(|s| s.id == target) {
                    s.name = text;
                }
            }
            PromptKind::NewSession => {
                let Some(current) = self.sessions.iter().find(|s| s.id == sid) else { return };
                let env = current.env.clone();
                let cwd = self
                    .panes
                    .get(&current.window().active)
                    .and_then(|p| p.cwd())
                    .unwrap_or_else(|| current.cwd.clone());
                let (cols, rows) = (current.cols, current.rows);
                let name = (!text.is_empty()).then_some(text);
                match self.create_session(name, Vec::new(), cwd.to_string_lossy().into_owned(), env, cols, rows) {
                    Ok(new) => self.switch_client(cid, new),
                    Err(e) => self.message(Some(cid), e),
                }
            }
            PromptKind::Search { pane, forward } => {
                if text.is_empty() {
                    return;
                }
                let found = self.panes.get_mut(&pane).map(|p| p.search(&text, forward));
                if found == Some(false) {
                    self.message(Some(cid), format!("no match for {text:?}"));
                }
            }
        }
    }

    fn set_drag(&mut self, cid: ClientId, drag: Option<Drag>) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.drag = drag;
        }
    }

    fn on_mouse(&mut self, cid: ClientId, m: Mouse) {
        if !self.config.mouse {
            return;
        }
        let now = Instant::now();
        if !matches!(m.kind, MouseKind::Moved) {
            self.adopt_client_size(cid);
        }
        let Some(client) = self.clients.get_mut(&cid) else { return };
        let sid = client.session;
        let status = self.sessions.iter().find(|s| s.id == sid).map_or(self.config.status, |s| s.status(&self.config));

        // Popups swallow the mouse; the wheel moves through pickers and help.
        if let Some(overlay) = client.overlay.as_mut() {
            match (overlay, m.kind) {
                (Overlay::Picker(p), MouseKind::ScrollUp) => p.move_by(-1),
                (Overlay::Picker(p), MouseKind::ScrollDown) => p.move_by(1),
                (Overlay::Help { scroll }, MouseKind::ScrollUp) => *scroll = scroll.saturating_sub(3),
                (Overlay::Help { scroll }, MouseKind::ScrollDown) => *scroll = scroll.saturating_add(3),
                _ => return,
            }
            self.dirty = true;
            return;
        }

        let status_row = match status {
            StatusPos::Top => Some(0),
            StatusPos::Bottom => Some(client.rows.saturating_sub(1)),
            StatusPos::Off => None,
        };
        let drag = client.drag.clone();
        let last_click = client.last_click;
        if drag.is_none() && status_row == Some(m.row) {
            let tab = client.tabs.iter().find(|(a, b, _)| m.col >= *a && m.col < *b).map(|t| t.2);
            let on_agents = client.agent_pill.is_some_and(|(a, b)| m.col >= a && m.col < b);
            match m.kind {
                MouseKind::Down(MouseButton::Left) => {
                    if on_agents {
                        self.run_action(Some(cid), sid, Action::Agents);
                    } else if let (Some(wid), Some(s)) = (tab, self.sessions.iter_mut().find(|s| s.id == sid)) {
                        s.select(wid);
                        self.acknowledge_active(sid);
                        self.dirty = true;
                    }
                }
                MouseKind::ScrollUp => self.run_action(Some(cid), sid, Action::PrevWindow),
                MouseKind::ScrollDown => self.run_action(Some(cid), sid, Action::NextWindow),
                _ => {}
            }
            return;
        }

        let Some(area) = self.session_area(sid) else { return };
        let Some(session) = self.sessions.iter().find(|s| s.id == sid) else { return };
        let geom = session.window().geometry(area, Pad::new(&self.config));
        let local = |rect: Rect| {
            let col = m.col.clamp(rect.x, rect.x + rect.width.saturating_sub(1)) - rect.x;
            let row = m.row.clamp(rect.y, rect.y + rect.height.saturating_sub(1)) - rect.y;
            (col, row)
        };

        match drag {
            Some(Drag::Border { path, area: split_area, axis }) => {
                match m.kind {
                    MouseKind::Drag(_) => {
                        let cells = match axis {
                            Axis::Horizontal => m.col as i32 - split_area.x as i32,
                            Axis::Vertical => m.row as i32 - split_area.y as i32,
                        };
                        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == sid) {
                            let window = session.window_mut();
                            window.layout.set_split(&path, split_area, cells);
                            window.preset = None;
                        }
                        self.relayout(sid);
                    }
                    MouseKind::Up(_) => self.set_drag(cid, None),
                    _ => {}
                }
                return;
            }
            Some(Drag::Select { pane, start, ty }) => {
                match m.kind {
                    MouseKind::Drag(_) => {
                        if let (Some(p), Some(rect)) = (self.panes.get_mut(&pane), geom.rect_of(pane)) {
                            let (col, row) = local(rect);
                            let end = p.point_at(col, row);
                            if end != start || ty != SelectionType::Simple {
                                p.select_range(ty, start, end);
                            } else {
                                p.clear_selection();
                            }
                            self.dirty = true;
                        }
                    }
                    MouseKind::Up(_) => {
                        self.set_drag(cid, None);
                        if let Some(text) = self.panes.get(&pane).and_then(|p| p.selection_text()) {
                            self.set_clipboard(text, Some(cid));
                        }
                    }
                    _ => {}
                }
                return;
            }
            Some(Drag::Forward { pane }) => {
                if matches!(m.kind, MouseKind::Up(_)) {
                    self.set_drag(cid, None);
                }
                if let (Some(p), Some(rect)) = (self.panes.get_mut(&pane), geom.rect_of(pane)) {
                    let (col, row) = local(rect);
                    p.send_mouse(m, col, row);
                }
                return;
            }
            None => {}
        }

        match m.kind {
            MouseKind::Down(button) => {
                if let Some(sep) = geom.sep_at(m.col, m.row) {
                    if button == MouseButton::Left {
                        let drag = Drag::Border { path: sep.path.clone(), area: sep.area, axis: sep.axis };
                        self.set_drag(cid, Some(drag));
                    }
                    return;
                }
                let Some((pid, rect)) = geom.pane_at(m.col, m.row) else { return };
                let (col, row) = local(rect);
                let clicks = match last_click {
                    Some((at, c, r, n)) if now.duration_since(at) < DOUBLE_CLICK && c == m.col && r == m.row => {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                self.focus_pane(sid, pid);
                let paste = self.paste_buffer.clone();
                let Some(pane) = self.panes.get_mut(&pid) else { return };
                let Some(client) = self.clients.get_mut(&cid) else { return };
                self.dirty = true;
                if pane.wants_mouse() {
                    pane.send_mouse(m, col, row);
                    client.drag = Some(Drag::Forward { pane: pid });
                    return;
                }
                match button {
                    MouseButton::Left => {
                        client.last_click = Some((now, m.col, m.row, clicks));
                        let ty = match clicks {
                            2 => SelectionType::Semantic,
                            3 => SelectionType::Lines,
                            _ => SelectionType::Simple,
                        };
                        let start = pane.point_at(col, row);
                        pane.clear_selection();
                        if ty != SelectionType::Simple {
                            pane.select_range(ty, start, start);
                        }
                        client.drag = Some(Drag::Select { pane: pid, start, ty });
                    }
                    MouseButton::Middle => {
                        if !pane.in_copy_mode() && !paste.is_empty() {
                            pane.send_paste(&paste);
                        }
                    }
                    MouseButton::Right => {}
                }
            }
            MouseKind::ScrollUp | MouseKind::ScrollDown => {
                let Some((pid, rect)) = geom.pane_at(m.col, m.row) else { return };
                let (col, row) = local(rect);
                let Some(pane) = self.panes.get_mut(&pid) else { return };
                let up = m.kind == MouseKind::ScrollUp;
                let mode = pane.mode();
                if pane.wants_mouse() {
                    pane.send_mouse(m, col, row);
                } else if !pane.in_copy_mode() && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
                    // Full-screen programs without mouse support get arrow
                    // keys, so the wheel still scrolls pagers and editors.
                    let key = Key::plain(if up { KeyCode::Up } else { KeyCode::Down });
                    for _ in 0..3 {
                        pane.write(input::encode_key(key, mode));
                    }
                } else {
                    pane.scroll(if up { 3 } else { -3 });
                }
                self.dirty = true;
            }
            MouseKind::Moved => {
                if let Some((pid, rect)) = geom.pane_at(m.col, m.row) {
                    if let Some(pane) = self.panes.get_mut(&pid) {
                        if pane.wants_mouse() && pane.mode().contains(TermMode::MOUSE_MOTION) {
                            pane.send_mouse(m, m.col - rect.x, m.row - rect.y);
                        }
                    }
                }
            }
            MouseKind::Up(_) | MouseKind::Drag(_) => {}
        }
    }

    // ===== actions ==========================================================

    pub fn run_action(&mut self, cid: Option<ClientId>, sid: SessionId, action: Action) {
        self.dirty = true;
        let Some(sidx) = self.session_index(sid) else { return };
        let Some(area) = self.session_area(sid) else { return };
        let active = self.sessions[sidx].window().active;
        let wid = self.sessions[sidx].active;
        let set_overlay = |server: &mut Server, overlay: Overlay| {
            if let Some(c) = cid.and_then(|id| server.clients.get_mut(&id)) {
                c.overlay = Some(overlay);
                c.back_to_sessions = None;
            }
        };

        match action {
            Action::None => {}

            // ----- windows -----
            Action::NewWindow => {
                let cwd = if self.config.inherit_cwd { self.panes.get(&active).and_then(|p| p.cwd()) } else { None };
                if let Err(e) = self.new_window(sid, None, cwd) {
                    self.message(cid, e);
                }
            }
            Action::NextWindow | Action::PrevWindow => {
                let s = &mut self.sessions[sidx];
                let n = s.windows.len();
                let i = s.active_index();
                let next = if action == Action::NextWindow { (i + 1) % n } else { (i + n - 1) % n };
                let wid = s.windows[next].id;
                s.select(wid);
                self.acknowledge_active(sid);
            }
            Action::LastWindow => {
                let s = &mut self.sessions[sidx];
                match s.last.filter(|l| s.windows.iter().any(|w| w.id == *l)) {
                    Some(l) => {
                        s.select(l);
                        self.acknowledge_active(sid);
                    }
                    None => self.message(cid, "no previous window"),
                }
            }
            Action::SelectWindow(n) => {
                let s = &mut self.sessions[sidx];
                let index = if n == 0 { 9 } else { n - 1 };
                match s.windows.get(index).map(|w| w.id) {
                    Some(wid) => {
                        s.select(wid);
                        self.acknowledge_active(sid);
                    }
                    None => self.message(cid, format!("no window {n}")),
                }
            }
            Action::KillWindow => {
                if cid.is_some() {
                    let title = window_title(self.sessions[sidx].window(), &self.panes);
                    let index = self.sessions[sidx].active_index() + 1;
                    set_overlay(
                        self,
                        Overlay::Confirm(Confirm {
                            text: format!("Close window {index} ({title})?"),
                            then: Kill::Window(sid, wid),
                        }),
                    );
                } else {
                    self.remove_window(sid, wid);
                }
            }
            Action::RenameWindow => {
                let text = window_title(self.sessions[sidx].window(), &self.panes);
                set_overlay(self, Overlay::Prompt(Prompt::new("Rename window", text, PromptKind::RenameWindow)));
            }
            Action::MoveWindowLeft | Action::MoveWindowRight => {
                let s = &mut self.sessions[sidx];
                let n = s.windows.len();
                let i = s.active_index();
                let j = if action == Action::MoveWindowLeft { (i + n - 1) % n } else { (i + 1) % n };
                s.windows.swap(i, j);
            }

            // ----- panes -----
            Action::SplitRight => self.split(cid, sid, Some(Axis::Horizontal)),
            Action::SplitDown => self.split(cid, sid, Some(Axis::Vertical)),
            Action::SplitAuto => self.split(cid, sid, None),
            Action::KillPane => {
                if cid.is_some() {
                    let name = self.panes.get(&active).map(|p| p.name.clone()).unwrap_or_default();
                    set_overlay(
                        self,
                        Overlay::Confirm(Confirm {
                            text: format!("Close this pane ({name})?"),
                            then: Kill::Pane(active),
                        }),
                    );
                } else {
                    self.close_pane(active);
                }
            }
            Action::Zoom => {
                let w = self.sessions[sidx].window_mut();
                if w.layout.count() > 1 {
                    w.zoomed = !w.zoomed;
                    self.relayout(sid);
                }
            }
            Action::Focus(dir) => {
                let w = self.sessions[sidx].window();
                let area = w.layout_area(area, Pad::new(&self.config));
                let geom = w.layout.geometry(area);
                let panes = &self.panes;
                let rank = |id: PaneId| panes.get(&id).map(|p| p.last_focus).unwrap_or(0);
                if let Some(next) = layout::neighbor(&geom.panes, area, active, dir, rank) {
                    self.focus_pane(sid, next);
                }
            }
            Action::NextPane | Action::PrevPane => {
                let panes = self.sessions[sidx].window().layout.panes();
                if let Some(i) = panes.iter().position(|p| *p == active) {
                    let n = panes.len();
                    let next = if action == Action::NextPane { (i + 1) % n } else { (i + n - 1) % n };
                    self.focus_pane(sid, panes[next]);
                }
            }
            Action::LastPane => {
                let w = self.sessions[sidx].window();
                match w.last.filter(|l| w.layout.contains(*l)) {
                    Some(l) => self.focus_pane(sid, l),
                    None => self.message(cid, "no previous pane"),
                }
            }
            Action::SwapNext | Action::SwapPrev => {
                let w = self.sessions[sidx].window_mut();
                let panes = w.layout.panes();
                if let Some(i) = panes.iter().position(|p| *p == active) {
                    let n = panes.len();
                    let other = if action == Action::SwapNext { (i + 1) % n } else { (i + n - 1) % n };
                    if panes[other] != active {
                        w.layout.swap(active, panes[other]);
                        w.zoomed = false;
                        self.relayout(sid);
                    }
                }
            }
            Action::Swap(dir) => {
                let w = self.sessions[sidx].window_mut();
                let area = w.layout_area(area, Pad::new(&self.config));
                let geom = w.layout.geometry(area);
                let panes = &self.panes;
                let rank = |id: PaneId| panes.get(&id).map(|p| p.last_focus).unwrap_or(0);
                if let Some(other) = layout::neighbor(&geom.panes, area, active, dir, rank) {
                    // The focused pane keeps the focus and takes the other's place.
                    w.layout.swap(active, other);
                    w.zoomed = false;
                    w.preset = None;
                    self.relayout(sid);
                }
            }
            Action::Arrange => {
                if self.sessions[sidx].window().layout.count() < 2 {
                    self.message(cid, "only one pane here; split first (Alt+Enter)");
                } else {
                    let w = self.sessions[sidx].window_mut();
                    if w.zoomed {
                        w.zoomed = false;
                        self.relayout(sid);
                    }
                    set_overlay(self, Overlay::Arrange);
                }
            }
            Action::Resize(dir, n) => {
                let w = self.sessions[sidx].window_mut();
                let area = w.layout_area(area, Pad::new(&self.config));
                if !w.zoomed && w.layout.resize(area, active, dir, n) {
                    w.preset = None;
                    self.relayout(sid);
                }
            }
            Action::NextLayout => {
                let w = self.sessions[sidx].window_mut();
                let panes = w.layout.panes();
                if panes.len() > 1 {
                    let kind = w.preset.map(|p| p.next()).unwrap_or(Preset::EvenHorizontal);
                    w.layout = Node::preset(kind, &panes);
                    w.preset = Some(kind);
                    w.zoomed = false;
                    self.relayout(sid);
                    self.message(cid, format!("layout: {}", kind.name()));
                }
            }
            Action::BreakPane => {
                let s = &mut self.sessions[sidx];
                if s.window().layout.count() < 2 {
                    self.message(cid, "this is the only pane in the window");
                    return;
                }
                let w = s.window_mut();
                w.layout.remove(active);
                w.zoomed = false;
                w.last = None;
                w.active = w.layout.panes()[0];
                let new_wid = self.id();
                let s = &mut self.sessions[sidx];
                s.windows.push(Window {
                    id: new_wid,
                    name: None,
                    layout: Node::Leaf(active),
                    active,
                    last: None,
                    zoomed: false,
                    sync: false,
                    preset: None,
                    bell: false,
                });
                s.select(new_wid);
                self.relayout(sid);
            }
            Action::JoinPane => {
                let cur_wid = self.sessions[sidx].active;
                let mut items = Vec::new();
                for s in &self.sessions {
                    for (i, w) in s.windows.iter().enumerate() {
                        if s.id == sid && w.id == cur_wid {
                            continue;
                        }
                        let title = window_title(w, &self.panes);
                        let label = if s.id == sid {
                            format!("{}: {title}", i + 1)
                        } else {
                            format!("{} / {}: {title}", s.name, i + 1)
                        };
                        let detail =
                            format!("{} pane{}", w.layout.count(), if w.layout.count() == 1 { "" } else { "s" });
                        items.push(PickItem {
                            label,
                            detail,
                            indent: 0,
                            current: false,
                            target: Target::JoinPane(s.id, w.id),
                        });
                    }
                }
                if items.is_empty() {
                    self.message(cid, "no other window to move this pane into");
                } else {
                    set_overlay(self, Overlay::Picker(Picker::new("Move pane to window", items)));
                }
            }
            Action::DisplayPanes => set_overlay(self, Overlay::PaneNumbers),
            Action::TogglePopup => {
                if let Some(cid) = cid {
                    self.toggle_popup(cid, sid);
                }
            }
            Action::ToggleSync => {
                let w = self.sessions[sidx].window_mut();
                w.sync = !w.sync;
                let state = if w.sync { "typing goes to all panes" } else { "typing goes to this pane only" };
                self.message(cid, state);
            }
            Action::ClearHistory => {
                if let Some(p) = self.panes.get_mut(&active) {
                    p.clear_history();
                }
            }

            // ----- sessions -----
            Action::NewSession => set_overlay(
                self,
                Overlay::Prompt(Prompt::new("New session name (empty for a number)", "", PromptKind::NewSession)),
            ),
            Action::NextSession | Action::PrevSession => {
                let n = self.sessions.len();
                let next = if action == Action::NextSession { (sidx + 1) % n } else { (sidx + n - 1) % n };
                let target = self.sessions[next].id;
                if let Some(cid) = cid {
                    self.switch_client(cid, target);
                }
            }
            Action::LastSession => {
                let last = cid.and_then(|id| self.clients.get(&id)).and_then(|c| c.last_session);
                match (cid, last) {
                    (Some(cid), Some(last)) => self.switch_client(cid, last),
                    _ => self.message(cid, "no previous session"),
                }
            }
            Action::RenameSession => {
                let text = self.sessions[sidx].name.clone();
                set_overlay(self, Overlay::Prompt(Prompt::new("Rename session", text, PromptKind::RenameSession(sid))));
            }
            Action::KillSession => {
                if cid.is_some() {
                    let name = self.sessions[sidx].name.clone();
                    set_overlay(
                        self,
                        Overlay::Confirm(Confirm {
                            text: format!("Kill session {name} and everything running in it?"),
                            then: Kill::Session(sid),
                        }),
                    );
                } else {
                    self.remove_session(sid);
                }
            }
            Action::Detach => {
                if let Some(cid) = cid {
                    let name = self.sessions[sidx].name.clone();
                    self.drop_client(cid, format!("[detached from session {name}]"));
                }
            }
            Action::Switcher => {
                let picker = self.build_switcher(sid);
                set_overlay(self, Overlay::Picker(picker));
            }
            Action::Sessions => {
                let picker = self.build_sessions(sid);
                set_overlay(self, Overlay::Picker(picker));
            }
            Action::Agents => match self.build_agents(sid) {
                Some(picker) => set_overlay(self, Overlay::Picker(picker)),
                None => self.message(cid, "no active agents"),
            },
            Action::NextAttention => self.jump_to_attention(cid, sid),
            Action::SaveSessions => match self.save_sessions_now() {
                Ok(n) => self.message(cid, format!("saved {n} session{}", if n == 1 { "" } else { "s" })),
                Err(e) => self.message(cid, e),
            },
            Action::RestoreSessions => {
                if let Some(cid) = cid {
                    self.offer_restore(cid, true);
                }
            }

            // ----- other -----
            Action::CopyMode | Action::CopyModePageUp => {
                if let Some(p) = self.panes.get_mut(&active) {
                    if action == Action::CopyMode && p.in_copy_mode() {
                        p.exit_copy();
                        return;
                    }
                    let entering = !p.in_copy_mode();
                    p.enter_copy();
                    if action == Action::CopyModePageUp {
                        let page = p.rows.max(2) as i32;
                        p.copy_scroll(page);
                    }
                    if entering {
                        if let Some(c) = cid.and_then(|id| self.clients.get_mut(&id)) {
                            let hint = "arrows move · Shift selects · Ctrl+c copies · Ctrl+f finds · Esc leaves";
                            c.message = Some((hint.into(), Instant::now() + MESSAGE_TIME * 2));
                        }
                    }
                }
            }
            Action::CopyLastOutput => {
                let text = self.panes.get(&active).map(|p| p.last_output.clone()).unwrap_or_default();
                if text.is_empty() {
                    self.message(cid, "no command output to copy");
                } else {
                    self.set_clipboard(text, cid);
                }
            }
            Action::QuickSelect => {
                let geom = self.sessions[sidx].window().geometry(area, Pad::new(&self.config));
                let mut rows = Vec::new();
                for (pid, rect) in geom.panes {
                    if let Some(p) = self.panes.get(&pid) {
                        for (dy, line) in p.visible_lines().into_iter().enumerate() {
                            rows.push((rect.x, rect.y + dy as u16, line));
                        }
                    }
                }
                let items = crate::overlay::scan_quick_hints(&rows);
                if items.is_empty() {
                    self.message(cid, "nothing to quick-select on screen");
                } else {
                    set_overlay(self, Overlay::Hints(crate::overlay::HintsOverlay { items, typed: String::new() }));
                }
            }
            Action::Paste => {
                if self.paste_buffer.is_empty() {
                    self.message(cid, "nothing copied yet");
                    return;
                }
                let text = self.paste_buffer.clone();
                for pid in self.input_targets(sid) {
                    if let Some(p) = self.panes.get_mut(&pid) {
                        if !p.in_copy_mode() {
                            p.send_paste(&text);
                        }
                    }
                }
            }
            Action::Palette => {
                let picker = self.build_palette();
                set_overlay(self, Overlay::Picker(picker));
            }
            Action::Help => set_overlay(self, Overlay::Help { scroll: 0 }),
            Action::SendPrefix => {
                let key = self.config.prefix;
                for pid in self.input_targets(sid) {
                    if let Some(p) = self.panes.get_mut(&pid) {
                        p.send_key(key);
                    }
                }
            }
            Action::ReloadConfig => {
                let text = self.reload_config().unwrap_or_else(|| "config reloaded".to_string());
                self.message(cid, text);
            }
            Action::Redraw => {
                // Clear the terminal and send every cell again, whatever
                // the terminal is believed to show.
                for (id, c) in self.clients.iter_mut() {
                    if cid.is_none_or(|cid| cid == *id) {
                        c.full_redraw = true;
                    }
                }
                self.dirty = true;
            }
            Action::Settings => set_overlay(self, Overlay::Settings(Box::new(settings::Panel::open()))),
        }
    }

    /// The default leader, Alt+Space, unless GNOME holds it on the desktop
    /// the last client attached from. A leader from the config always wins.
    fn pick_leader(&mut self) {
        if !self.config.prefix_chosen {
            self.config.prefix = if self.gnome_took_leader { GNOME_LEADER } else { Key::alt(' ') };
        }
    }

    /// Read the config file again and apply it everywhere. Returns the first
    /// problem found in it.
    fn reload_config(&mut self) -> Option<String> {
        let had_mouse = self.config.mouse;
        let had_extended = self.config.extended_keys;
        self.config = Config::load();
        self.pick_leader();
        let mouse = self.config.mouse;
        let extended = self.config.extended_keys;
        let colors = self.terminal_colors();
        for c in self.clients.values_mut() {
            c.full_redraw = true;
            c.pending.extend_from_slice(&colors);
            if mouse != had_mouse {
                c.pending.extend_from_slice(if mouse { MOUSE_ON } else { MOUSE_OFF });
            }
            if extended != had_extended && !c.plain {
                c.pending.extend_from_slice(if extended { crate::client::KEYS_ON } else { crate::client::KEYS_OFF });
            }
        }
        let sids: Vec<SessionId> = self.sessions.iter().map(|s| s.id).collect();
        for s in sids {
            self.relayout(s);
        }
        self.config.warnings.first().cloned()
    }

    /// A key in the settings panel. Returns false when the panel closes.
    fn settings_key(&mut self, cid: ClientId, panel: &mut settings::Panel, key: Key) -> bool {
        use settings::{Kind, Mode, RowId, SETTINGS};
        use KeyCode::*;
        let plain = key.mods == 0;
        let cancel = (key.code == Esc && plain) || (key.mods == CTRL && matches!(key.code, Char('c') | Char('g')));
        let rows = panel.rows(&self.config);
        panel.selected = panel.selected.min(rows.len().saturating_sub(1));
        let id = rows.get(panel.selected).map(|r| r.id.clone());
        let setting = match &id {
            Some(RowId::Setting(i)) => Some(&SETTINGS[*i]),
            _ => None,
        };
        // (what to write, message on success)
        let mut saved: Option<(Result<(), String>, String)> = None;

        match panel.mode.clone() {
            Mode::Capture => {
                panel.mode = Mode::Browse;
                if cancel {
                    return true;
                }
                match (&id, setting) {
                    (_, Some(set)) if set.kind == Kind::Leader => {
                        if key.mods & (CTRL | ALT | SUPER) == 0 {
                            self.message(Some(cid), "the leader needs Ctrl, Alt or Super, or typing would trigger it");
                            return true;
                        }
                        let spec = settings::key_spec(key);
                        saved = Some((
                            settings::write("prefix", Some(toml_edit::value(spec)), panel.scope),
                            format!("leader is now {}", keys::key_label(key)),
                        ));
                    }
                    (Some(RowId::Binding(action)), _) => {
                        if key == self.config.prefix {
                            self.message(Some(cid), "that is the leader key itself");
                            return true;
                        }
                        let result = settings::bind(&self.config, action, key);
                        let text = match &result {
                            Ok((chord, before)) => {
                                let shown = if *chord {
                                    keys::key_label(key)
                                } else {
                                    format!("{} {}", keys::key_label(self.config.prefix), keys::key_label(key))
                                };
                                let was = before.as_ref().map(|a| format!(" (it was: {})", a.describe()));
                                format!("{shown}: {}{}", action.describe(), was.unwrap_or_default())
                            }
                            Err(_) => String::new(),
                        };
                        saved = Some((result.map(|_| ()), text));
                    }
                    _ => {}
                }
            }
            Mode::Edit(mut input) => {
                if cancel {
                    panel.mode = Mode::Browse;
                } else if key.code == Enter && plain {
                    if let Some(set) = setting {
                        let text = input.as_str();
                        let value = if text.trim().is_empty() && set.kind == Kind::Text {
                            Ok(None)
                        } else {
                            settings::parse_input(set, text).map(Some)
                        };
                        match value {
                            Ok(v) => {
                                panel.mode = Mode::Browse;
                                saved = Some((
                                    settings::write(set.key, v, panel.scope),
                                    saved_text(panel, set.key, "saved"),
                                ));
                            }
                            Err(e) => self.message(Some(cid), e),
                        }
                    }
                } else {
                    input.handle_key(key);
                    panel.mode = Mode::Edit(input);
                }
            }
            Mode::Browse => match key.code {
                _ if cancel => {
                    if panel.query.is_empty() {
                        return false;
                    }
                    panel.query.clear();
                    panel.selected = 0;
                }
                Up => panel.move_by(-1, rows.len()),
                Down => panel.move_by(1, rows.len()),
                PageUp => panel.move_by(-10, rows.len()),
                PageDown => panel.move_by(10, rows.len()),
                Home => panel.selected = 0,
                End => panel.selected = rows.len().saturating_sub(1),
                Tab if plain => {
                    panel.scope = match panel.scope {
                        settings::Scope::Shared => settings::Scope::Own,
                        settings::Scope::Own => settings::Scope::Shared,
                    };
                    self.message(Some(cid), format!("{}: Tab switches back", settings::theme_heading(panel.scope)));
                }
                Delete => match (&id, setting) {
                    (_, Some(set)) => {
                        saved = Some((settings::write(set.key, None, panel.scope), saved_text(panel, set.key, "reset")))
                    }
                    (Some(RowId::Binding(a)), _) => {
                        saved = Some((settings::reset_binding(a), format!("{}: default keys", a.describe())))
                    }
                    _ => {}
                },
                Enter | Left | Right if key.mods & !SHIFT == 0 => {
                    let step: i64 = match key.code {
                        Left => -1,
                        Right => 1,
                        _ => 0,
                    };
                    match (&id, setting) {
                        (Some(RowId::Binding(_)), _) if step == 0 => panel.mode = Mode::Capture,
                        (_, Some(set)) => {
                            let theme = match panel.scope {
                                settings::Scope::Shared => &panel.shared_theme,
                                settings::Scope::Own => &self.config.theme,
                            };
                            let (now, _) = settings::current_in(set, &self.config, theme);
                            let value = match set.kind {
                                Kind::Bool => Some(toml_edit::value(now != "on")),
                                Kind::Choice(options) => {
                                    let i = options.iter().position(|o| *o == now).unwrap_or(0) as i64;
                                    let n = options.len() as i64;
                                    let next = (i + if step == 0 { 1 } else { step }).rem_euclid(n);
                                    Some(toml_edit::value(options[next as usize]))
                                }
                                Kind::Number { step: by, min, max, .. } if step != 0 => {
                                    let by = if key.mods & SHIFT != 0 { by * 10 } else { by };
                                    let n = (settings::number(set, &self.config) + step * by).clamp(min, max);
                                    Some(toml_edit::value(n))
                                }
                                Kind::Leader if step == 0 => {
                                    panel.mode = Mode::Capture;
                                    None
                                }
                                Kind::Number { .. } | Kind::Text | Kind::Color if step == 0 => {
                                    let start = match set.kind {
                                        Kind::Number { .. } => settings::number(set, &self.config).to_string(),
                                        _ => now,
                                    };
                                    panel.mode = Mode::Edit(TextInput::from_text(start));
                                    None
                                }
                                _ => None,
                            };
                            if let Some(v) = value {
                                saved = Some((
                                    settings::write(set.key, Some(v), panel.scope),
                                    saved_text(panel, set.key, "saved"),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {
                    if panel.query.handle_key(key) == TextEdit::Changed {
                        panel.select_best(&self.config);
                    }
                }
            },
        }

        if let Some((result, text)) = saved {
            match result {
                Ok(()) => {
                    let problem = self.reload_config();
                    panel.reread();
                    self.message(Some(cid), problem.unwrap_or(text));
                }
                Err(e) => self.message(Some(cid), e),
            }
        }
        true
    }

    fn build_switcher(&self, current: SessionId) -> Picker {
        let tidy = |p: PathBuf| tidy_path(&p);
        let mut items = Vec::new();
        for s in &self.sessions {
            let attached = self.clients.values().filter(|c| c.session == s.id).count();
            let n = s.windows.len();
            items.push(PickItem {
                label: s.name.clone(),
                detail: format!(
                    "{n} window{}{}",
                    if n == 1 { "" } else { "s" },
                    if attached > 0 { ", attached" } else { "" }
                ),
                indent: 0,
                current: false,
                target: Target::Session(s.id),
            });
            for (i, w) in s.windows.iter().enumerate() {
                let panes = w.layout.panes();
                let cwd = self.panes.get(&w.active).and_then(|p| p.cwd()).map(tidy).unwrap_or_default();
                items.push(PickItem {
                    label: format!("{}: {}", i + 1, window_title(w, &self.panes)),
                    detail: if panes.len() > 1 { format!("{} panes", panes.len()) } else { cwd },
                    indent: 1,
                    current: s.id == current && w.id == s.active,
                    target: Target::Window(s.id, w.id),
                });
                if panes.len() > 1 {
                    for (n, pid) in panes.iter().enumerate() {
                        let Some(p) = self.panes.get(pid) else { continue };
                        let badge = p.program_status.map_or("", |st| st.symbol());
                        items.push(PickItem {
                            label: format!("{}.{} {}{badge}", i + 1, n + 1, p.name),
                            detail: p.cwd().map(tidy).unwrap_or_default(),
                            indent: 2,
                            current: false,
                            target: Target::Pane(s.id, w.id, *pid),
                        });
                    }
                }
            }
        }
        Picker::new("Go to", items)
    }

    /// Overview of all running AI agent panes (and any pane reporting an
    /// explicit status or needing attention) across all sessions, most urgent first.
    fn build_agents(&self, current: SessionId) -> Option<Picker> {
        let now = Instant::now();
        let mut entries: Vec<(u8, u64, PickItem)> = Vec::new();
        for s in &self.sessions {
            for (i, w) in s.windows.iter().enumerate() {
                let win_title = window_title(w, &self.panes);
                for pid in w.layout.panes() {
                    let Some(p) = self.panes.get(&pid) else { continue };
                    if p.agent.is_none() && p.program_status.is_none() && !p.attention {
                        continue;
                    }
                    let status = p.program_status.unwrap_or(if p.attention {
                        crate::status::ProgramStatus::Blocked
                    } else {
                        crate::status::ProgramStatus::Idle
                    });
                    let urgency = status.urgency();
                    let age = p.status_since.map(|t| now.duration_since(t).as_secs()).unwrap_or(0);
                    let agent_name = p.agent.as_deref().unwrap_or(&p.name);
                    let loc = format!("{}:{} {}", s.name, i + 1, win_title);
                    let label = format!("{} {}  {}", status.icon(), agent_name, loc);

                    let mut parts: Vec<String> = Vec::new();
                    let state_text = if age > 0 && status != crate::status::ProgramStatus::Idle {
                        format!("{} {}", status.label(), format_age(age))
                    } else {
                        status.label().to_string()
                    };
                    parts.push(state_text);
                    if let Some(note) = &p.status_note {
                        parts.push(note.clone());
                    } else if !p.title.is_empty() && !p.title.eq_ignore_ascii_case(agent_name) {
                        parts.push(p.title.clone());
                    }
                    if let Some((dir, branch)) = &p.place {
                        let base =
                            dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| tidy_path(dir));
                        match branch {
                            Some(b) => parts.push(format!("{base} ({b})")),
                            None => parts.push(base),
                        }
                    }
                    let is_current = s.id == current && w.id == s.active && w.active == pid;
                    entries.push((
                        urgency,
                        age,
                        PickItem {
                            label,
                            detail: parts.join(" · "),
                            indent: 0,
                            current: is_current,
                            target: Target::Pane(s.id, w.id, pid),
                        },
                    ));
                }
            }
        }
        if entries.is_empty() {
            return None;
        }
        // Highest urgency first; within the same urgency, longest-waiting/oldest first.
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let items: Vec<PickItem> = entries.into_iter().map(|(_, _, item)| item).collect();
        let mut picker = Picker::new("Agents", items);
        // Select the most urgent agent at the top rather than the current pane.
        picker.selected = 0;
        Some(picker)
    }

    /// The session manager: one row per session with its windows and the
    /// directory of its focused pane.
    fn build_sessions(&self, current: SessionId) -> Picker {
        let mut items = Vec::new();
        for s in &self.sessions {
            let attached = self.clients.values().any(|c| c.session == s.id);
            let tabs: Vec<String> = s.windows.iter().map(|w| window_title(w, &self.panes)).collect();
            let cwd = self.panes.get(&s.window().active).and_then(|p| p.cwd()).map(|p| tidy_path(&p));
            let mut detail = tabs.join(" · ");
            if let Some(cwd) = cwd {
                detail = format!("{detail}   {cwd}");
            }
            items.push(PickItem {
                label: if attached && s.id != current { format!("{} (attached)", s.name) } else { s.name.clone() },
                detail,
                indent: 0,
                current: s.id == current,
                target: Target::Session(s.id),
            });
        }
        let mut picker = Picker::new("Sessions", items);
        picker.manage = true;
        picker
    }

    fn build_palette(&self) -> Picker {
        let prefix = keys::key_label(self.config.prefix);
        let items = Action::palette()
            .into_iter()
            .map(|action| {
                let mut bound: Vec<String> = self
                    .config
                    .direct_table
                    .iter()
                    .filter(|(_, a)| *a == action)
                    .map(|(k, _)| keys::key_label(*k))
                    .take(1)
                    .collect();
                bound.extend(
                    self.config
                        .prefix_table
                        .iter()
                        .filter(|(_, a)| *a == action)
                        .map(|(k, _)| format!("{prefix} {}", keys::key_label(*k)))
                        .take(1),
                );
                PickItem {
                    label: action.describe(),
                    detail: bound.join("  or  "),
                    indent: 0,
                    current: false,
                    target: Target::Action(action),
                }
            })
            .collect();
        Picker::new("Commands", items)
    }
}

pub const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
pub const MOUSE_OFF: &[u8] = b"\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1006l";

// ===== process setup ========================================================

/// Directory holding the socket, the lock and the server log.
pub fn runtime_dir() -> PathBuf {
    // SAFETY: getuid has no failure modes.
    let uid = unsafe { libc::getuid() };
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("nerdmux");
    }
    let tmp = std::env::var_os("TMPDIR").filter(|d| !d.is_empty()).map(PathBuf::from);
    tmp.unwrap_or_else(|| PathBuf::from("/tmp")).join(format!("nerdmux-{uid}"))
}

/// Send a pane's text as a client's program output, ending in a newline.
fn send_text(link: &Link, mut text: String) {
    if !text.is_empty() {
        text.push('\n');
        let _ = link.send(S2C::Output(text.into_bytes()));
    }
}

pub fn default_socket() -> PathBuf {
    std::env::var_os("NERDMUX_SOCKET")
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var_os("NERDMUX").filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| runtime_dir().join("default.sock"))
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Every pane needs a few descriptors and the default soft limit on macOS
/// is only 256, so ask for more room up front.
fn raise_fd_limit() {
    const WANT: libc::rlim_t = 4096;
    // SAFETY: plain getrlimit/setrlimit calls on a properly sized struct.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        let target = if lim.rlim_max == libc::RLIM_INFINITY { WANT } else { WANT.min(lim.rlim_max) };
        if lim.rlim_cur < target {
            lim.rlim_cur = target;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}

/// Refuse to use a default runtime directory someone else controls: the
/// client sends its environment to whatever listens on the socket there.
pub fn check_private_dir(socket: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some(dir) = socket.parent() else { return Ok(()) };
    if dir != runtime_dir() {
        return Ok(());
    }
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return Ok(()) };
    // SAFETY: getuid has no failure modes.
    let uid = unsafe { libc::getuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        anyhow::bail!(
            "{} must be a directory owned by you and closed to others (chmod 700); refusing to use it",
            dir.display()
        );
    }
    Ok(())
}

/// Run the server on `socket` until its last session ends.
pub fn serve(socket: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;

    let dir = socket.parent().unwrap_or(Path::new("/tmp"));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    check_private_dir(socket)?;

    // One server per socket: hold an exclusive lock for our whole life.
    // Append `.lock` rather than replacing the extension so `-S foo.lock`
    // cannot collide with the socket itself.
    let mut lock_os = socket.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&lock_path)?;
    // A server that is shutting down may still hold it for a moment, so
    // retry briefly; if it stays taken, a healthy server is already running.
    let deadline = Instant::now() + Duration::from_secs(3);
    // SAFETY: flock on a file descriptor we own.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if Instant::now() >= deadline {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_file(socket);
    // Restrict umask while binding so the socket is never world/group-accessible,
    // even briefly in a shared directory such as `/tmp`.
    // SAFETY: called before spawning any threads; restores previous umask immediately.
    let listener = {
        let prev = unsafe { libc::umask(0o077) };
        let res = UnixListener::bind(socket);
        unsafe { libc::umask(prev) };
        res?
    };
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));

    // SAFETY: setting standard signal dispositions before any thread exists.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let _ = std::env::set_current_dir("/");
    raise_fd_limit();

    let (tx, rx) = mpsc::sync_channel::<Event>(256);
    let accept_tx = tx.clone();
    thread::Builder::new().name("accept".into()).spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if accept_tx.send(Event::NewClient(stream)).is_err() {
                        break;
                    }
                }
                // Out of descriptors or similar: wait rather than spin.
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    })?;

    // SIGTERM (a reboot, a logout) and SIGINT stop the server without
    // touching the snapshot, so the sessions are offered back next time.
    let terminating = Arc::new(AtomicBool::new(false));
    if let Ok(mut signals) =
        signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT])
    {
        let term_flag = terminating.clone();
        let wake_tx = tx.clone();
        let _ = thread::Builder::new().name("signals".into()).spawn(move || {
            if signals.forever().next().is_some() {
                term_flag.store(true, Ordering::SeqCst);
                let _ = wake_tx.try_send(Event::Wake);
            }
        });
    } else {
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            let _ = signal_hook::flag::register(signal, terminating.clone());
        }
    }
    let server = Server::new(socket.to_string_lossy().into_owned(), tx, terminating);
    server.run(rx);
    // The lock file stays: removing it could let two servers hold "the" lock.
    drop(lock);
    Ok(())
}
