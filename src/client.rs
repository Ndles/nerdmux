//! The client: puts the terminal in raw mode, forwards input events to the
//! server and writes whatever the server draws.

use crate::proto::{
    read_msg, write_msg, Key, KeyCode, Mouse, MouseButton, MouseKind, Request, ALT, C2S, CTRL, PROTOCOL_VERSION, S2C,
    SHIFT, SUPER,
};
use crate::server::MOUSE_OFF;
use anyhow::{bail, Context};
use crossterm::event::{self, Event, KeyEventKind, KeyModifiers, MouseEventKind};
use std::io::{IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The server went away before answering; worth one more try, since it was
/// most likely shutting down just as we connected.
#[derive(Debug)]
struct ServerGone;

impl std::fmt::Display for ServerGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the nerdmux server closed the connection")
    }
}

impl std::error::Error for ServerGone {}

/// Save the window title, enter the alternate screen, turn on bracketed paste.
const ENTER: &[u8] = b"\x1b[22;0t\x1b[?1049h\x1b[?2004h\x1b[H\x1b[2J";
/// Undo `ENTER`, and give back the cursor shape, cursor and background colors and title.
const LEAVE_TAIL: &[u8] =
    b"\x1b[?2004l\x1b[0 q\x1b]112\x07\x1b]111\x07\x1b[0m\x1b[?25h\x1b[?2026l\x1b[?1049l\x1b[23;0t";
/// Kitty keyboard protocol: report chords unambiguously (flag 1) together
/// with the shifted character (flag 4). This is what makes Super and
/// Ctrl+Shift chords reach us on terminals that support it.
pub const KEYS_ON: &[u8] = b"\x1b[>5u";
pub const KEYS_OFF: &[u8] = b"\x1b[<u";

static EXTENDED_KEYS: AtomicBool = AtomicBool::new(false);
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut seq = Vec::with_capacity(KEYS_OFF.len() + MOUSE_OFF.len() + LEAVE_TAIL.len());
    if EXTENDED_KEYS.swap(false, Ordering::SeqCst) {
        seq.extend_from_slice(KEYS_OFF);
    }
    seq.extend_from_slice(MOUSE_OFF);
    seq.extend_from_slice(LEAVE_TAIL);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&seq);
    let _ = out.flush();
    let _ = crossterm::terminal::disable_raw_mode();
}

/// Restores the terminal on any exit path, including early `?` errors.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn spawn_server(socket: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = socket.parent().context("socket path has no directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(socket.with_extension("log"))?;
    let exe = std::env::current_exe().context("cannot find my own executable")?;
    let mut cmd = Command::new(exe);
    cmd.env_clear().envs(host_env());
    cmd.arg("__server").arg(socket).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // SAFETY: setsid is async-signal-safe; it detaches the server from this
    // terminal so closing the terminal does not take the sessions with it.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // The server forks once more and its first process exits at once, so
    // waiting here returns immediately and leaves no zombie behind.
    let status = cmd.spawn().context("cannot start the nerdmux server")?.wait()?;
    if !status.success() {
        bail!("the nerdmux server failed to start; see {}", socket.with_extension("log").display());
    }
    Ok(())
}

fn connect(socket: &Path, start: bool) -> anyhow::Result<Option<UnixStream>> {
    crate::server::check_private_dir(socket)?;
    if let Ok(s) = UnixStream::connect(socket) {
        return Ok(Some(s));
    }
    if !start {
        return Ok(None);
    }
    spawn_server(socket)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(s) = UnixStream::connect(socket) {
            return Ok(Some(s));
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("the nerdmux server did not start; see {}", socket.with_extension("log").display())
}

/// A crossterm key as nerdmux's own; `None` for releases and keys a
/// terminal program cannot be sent.
pub fn convert_key(k: event::KeyEvent) -> Option<Key> {
    use event::KeyCode as K;
    if k.kind == KeyEventKind::Release {
        return None;
    }
    let mut mods = 0u8;
    if k.modifiers.contains(KeyModifiers::SHIFT) {
        mods |= SHIFT;
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        mods |= ALT;
    }
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        mods |= CTRL;
    }
    if k.modifiers.contains(KeyModifiers::SUPER) {
        mods |= SUPER;
    }
    let code = match k.code {
        K::Char(c) => KeyCode::Char(c),
        K::Null => {
            mods |= CTRL;
            KeyCode::Char(' ')
        }
        K::Enter => KeyCode::Enter,
        K::Tab => KeyCode::Tab,
        K::BackTab => KeyCode::BackTab,
        K::Backspace => KeyCode::Backspace,
        K::Esc => KeyCode::Esc,
        K::Left => KeyCode::Left,
        K::Right => KeyCode::Right,
        K::Up => KeyCode::Up,
        K::Down => KeyCode::Down,
        K::Home => KeyCode::Home,
        K::End => KeyCode::End,
        K::PageUp => KeyCode::PageUp,
        K::PageDown => KeyCode::PageDown,
        K::Insert => KeyCode::Insert,
        K::Delete => KeyCode::Delete,
        K::F(n) if (1..=12).contains(&n) => KeyCode::F(n),
        _ => return None,
    };
    Some(Key::new(code, mods))
}

pub fn convert_mouse(m: event::MouseEvent) -> Option<Mouse> {
    let button = |b: event::MouseButton| match b {
        event::MouseButton::Left => MouseButton::Left,
        event::MouseButton::Middle => MouseButton::Middle,
        event::MouseButton::Right => MouseButton::Right,
    };
    let kind = match m.kind {
        MouseEventKind::Down(b) => MouseKind::Down(button(b)),
        MouseEventKind::Up(b) => MouseKind::Up(button(b)),
        MouseEventKind::Drag(b) => MouseKind::Drag(button(b)),
        MouseEventKind::Moved => MouseKind::Moved,
        MouseEventKind::ScrollUp => MouseKind::ScrollUp,
        MouseEventKind::ScrollDown => MouseKind::ScrollDown,
        _ => return None,
    };
    let mut mods = 0u8;
    if m.modifiers.contains(KeyModifiers::SHIFT) {
        mods |= SHIFT;
    }
    if m.modifiers.contains(KeyModifiers::ALT) {
        mods |= ALT;
    }
    if m.modifiers.contains(KeyModifiers::CONTROL) {
        mods |= CTRL;
    }
    Some(Mouse { kind, col: m.column, row: m.row, mods })
}

/// Our environment as the server and the panes should see it.
fn host_env() -> Vec<(String, String)> {
    let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    outside_snap(env)
}

/// A terminal installed as a snap (Alacritty from the Snap Store, say) starts
/// us inside the snap's environment: its own GIO modules, which make
/// gsettings read only the defaults, its graphics drivers, its cache. Leave
/// all of that to the snap, so the server and the panes see the system.
pub fn outside_snap(env: Vec<(String, String)>) -> Vec<(String, String)> {
    let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let Some(snap) = get("SNAP") else { return env };
    let mut roots: Vec<String> = [Some(snap), get("SNAP_USER_DATA"), get("SNAP_USER_COMMON")]
        .into_iter()
        .flatten()
        .map(|r| format!("{}/", r.trim_end_matches('/')))
        .collect();
    roots.push("/var/lib/snapd/lib/".into());
    let in_snap = |entry: &str| roots.iter().any(|r| entry.starts_with(r.as_str()) || format!("{entry}/") == *r);
    env.into_iter()
        .filter(|(k, _)| !k.starts_with("SNAP") && k != "__EGL_VENDOR_LIBRARY_DIRS")
        .filter_map(|(k, v)| {
            let kept: Vec<&str> = v.split(':').filter(|e| !in_snap(e)).collect();
            match kept.len() {
                n if n == v.split(':').count() => Some((k, v)),
                0 => None,
                _ => Some((k, kept.join(":"))),
            }
        })
        .collect()
}

fn hello(request: Request, cols: u16, rows: u16) -> C2S {
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
    let env = host_env().into_iter().filter(|(k, _)| k != "NERDMUX" && k != "NERDMUX_PANE").collect();
    C2S::Hello { version: PROTOCOL_VERSION, cols, rows, cwd, env, request }
}

/// Send a request that does not take over the terminal and print the answer.
fn one_shot(mut stream: UnixStream, request: Request) -> anyhow::Result<i32> {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    write_msg(&mut stream, &hello(request, cols, rows))?;
    let mut received_any = false;
    loop {
        match read_msg::<_, S2C>(&mut stream) {
            Ok(S2C::Exit { message, code }) => {
                if !message.is_empty() {
                    if code == 0 {
                        println!("{message}");
                    } else {
                        eprintln!("{message}");
                    }
                }
                return Ok(code);
            }
            // Only `run` sends text, and it goes where a program's output goes.
            Ok(S2C::Output(bytes)) => {
                received_any = true;
                let mut out = std::io::stdout();
                out.write_all(&bytes)?;
                out.flush()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(e.into()),
            Err(_) if !received_any => return Err(ServerGone.into()),
            Err(e) => return Err(e).context("the nerdmux server closed the connection"),
        }
    }
}

fn interactive(mut stream: UnixStream, request: Request) -> anyhow::Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("nerdmux needs a terminal to attach to (stdin and stdout must be a tty)");
    }
    let (cols, rows) = crossterm::terminal::size().context("cannot read the terminal size")?;
    // A plain client's keys come from the program around it, which speaks
    // plain terminal input; asking about extended keys would only cost a
    // timeout.
    let plain = matches!(request, Request::AttachPlain { .. });
    write_msg(&mut stream, &hello(request, cols, rows))?;

    // Wait for the first answer before touching the terminal, so errors
    // such as "no such session" print normally.
    let first = match read_msg::<_, S2C>(&mut stream) {
        Ok(S2C::Exit { message, code }) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            return Ok(code);
        }
        Ok(S2C::Output(bytes)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(e.into()),
        Err(_) => return Err(ServerGone.into()),
    };

    // From here on a vanished terminal must not kill us before the
    // terminal state is restored.
    // SAFETY: changing a signal disposition; no handler code is involved.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    crossterm::terminal::enable_raw_mode().context("cannot switch the terminal to raw mode")?;
    TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
    let _guard = TerminalGuard;
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
    // `kill` or a closing terminal should still leave the terminal usable.
    if let Ok(mut signals) = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ]) {
        thread::Builder::new().name("signals".into()).spawn(move || {
            if signals.forever().next().is_some() {
                restore_terminal();
                std::process::exit(1);
            }
        })?;
    }
    let mut out = std::io::stdout();
    // Ask before drawing anything: the answer arrives on the input stream.
    let extended = !plain
        && crate::config::Config::load().extended_keys
        && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    out.write_all(ENTER)?;
    if extended {
        EXTENDED_KEYS.store(true, Ordering::SeqCst);
        out.write_all(KEYS_ON)?;
    }
    out.write_all(&first)?;
    out.flush()?;

    // crossterm starts listening for SIGWINCH only when its event reader is
    // first used, so a resize between reading the size above and now was
    // lost, and every frame went to a terminal of a different size (rows
    // past the bottom land on the last row). Start the reader, then check
    // the size once more.
    let _ = event::poll(std::time::Duration::ZERO);
    if let Ok((c, r)) = crossterm::terminal::size() {
        if (c, r) != (cols, rows) {
            write_msg(&mut stream, &C2S::Resize(c, r))?;
        }
    }

    let mut input = stream.try_clone()?;
    thread::Builder::new().name("input".into()).spawn(move || loop {
        let msg = match event::read() {
            Ok(Event::Key(k)) => convert_key(k).map(C2S::Key),
            Ok(Event::Mouse(m)) => convert_mouse(m).map(C2S::Mouse),
            Ok(Event::Paste(text)) => Some(C2S::Paste(text)),
            Ok(Event::Resize(c, r)) => Some(C2S::Resize(c, r)),
            Ok(_) => None,
            Err(_) => break,
        };
        if let Some(msg) = msg {
            if write_msg(&mut input, &msg).is_err() {
                break;
            }
        }
    })?;

    let (message, code) = loop {
        match read_msg::<_, S2C>(&mut stream) {
            Ok(S2C::Output(bytes)) => {
                if out.write_all(&bytes).and_then(|_| out.flush()).is_err() {
                    break (String::new(), 1);
                }
            }
            Ok(S2C::Exit { message, code }) => break (message, code),
            Err(_) => break ("[lost the nerdmux server]".to_string(), 1),
        }
    };
    drop(_guard);
    if !message.is_empty() {
        println!("{message}");
    }
    Ok(code)
}

#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> Option<libc::pid_t> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `getsockopt(SO_PEERCRED)` fills `ucred` when it returns 0.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && cred.pid > 0
            && cred.uid == libc::getuid()
        {
            Some(cred.pid)
        } else {
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> Option<libc::pid_t> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `getsockopt(LOCAL_PEERPID)` fills `pid_t` when it returns 0.
    unsafe {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        ) == 0
            && pid > 0
        {
            Some(pid)
        } else {
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_pid(_stream: &UnixStream) -> Option<libc::pid_t> {
    None
}

/// An older server (before protocol v8) closes the connection on unknown
/// `KillServerSave` instead of stopping. If it is still listening on `socket`,
/// stop it with SIGTERM so it exits cleanly while keeping its auto-saved
/// live snapshot on disk.
fn stop_older_server_preserving_snapshot(socket: &Path) -> Option<i32> {
    let probe = UnixStream::connect(socket).ok()?;
    let pid = peer_pid(&probe);
    drop(probe);
    let Some(pid) = pid.filter(|&p| p as u32 != std::process::id()) else {
        eprintln!(
            "nerdmux: the running server is an older version that does not support `kill-server --save`; run `nerdmux kill-server` to stop it"
        );
        return Some(1);
    };
    // SAFETY: `pid` is the same-user process listening on our private socket.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        eprintln!(
            "nerdmux: the running server is an older version that does not support `kill-server --save`; run `nerdmux kill-server` to stop it"
        );
        return Some(1);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if UnixStream::connect(socket).is_err() {
            println!("stopped older server (kept its last auto-saved snapshot)");
            return Some(0);
        }
        thread::sleep(Duration::from_millis(25));
    }
    eprintln!("nerdmux: sent SIGTERM to older server (pid {pid}) but it is still stopping; try again in a moment");
    Some(1)
}

pub fn run(socket: &Path, request: Request) -> anyhow::Result<i32> {
    let attaches = match &request {
        Request::Attach { .. } | Request::AttachPlain { .. } | Request::Restore => true,
        Request::New { detached, .. } | Request::Up { detached, .. } => !detached,
        _ => false,
    };
    let may_start = matches!(
        &request,
        Request::New { .. }
            | Request::Attach { create: true, .. }
            | Request::AttachPlain { .. }
            | Request::Restore
            | Request::Up { .. }
    );
    // A plain client is made to run inside another program, so it may.
    let nests = !matches!(request, Request::AttachPlain { .. });
    if attaches && nests && std::env::var_os("NERDMUX").is_some_and(|v| !v.is_empty()) {
        bail!("already inside nerdmux; use the session manager (Alt+Space s) to change session, or unset $NERDMUX to nest anyway");
    }
    let retryable = !matches!(request, Request::Run { .. } | Request::Send { .. } | Request::KillServerSave);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let Some(stream) = connect(socket, may_start)? else {
            if matches!(request, Request::List) {
                println!("no nerdmux server is running");
                return Ok(0);
            }
            eprintln!("nerdmux: no server is running; start one with `nerdmux`");
            return Ok(1);
        };
        let result = if attaches { interactive(stream, request.clone()) } else { one_shot(stream, request.clone()) };
        match result {
            Err(e) if matches!(request, Request::KillServerSave) && e.is::<ServerGone>() => {
                if let Some(code) = stop_older_server_preserving_snapshot(socket) {
                    return Ok(code);
                }
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(150));
                    continue;
                }
                return Err(e);
            }
            Err(e) if retryable && e.is::<ServerGone>() && attempt < 3 => thread::sleep(Duration::from_millis(150)),
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn a_snap_keeps_its_environment_to_itself() {
        let out = outside_snap(env(&[
            ("SNAP", "/snap/alacritty/180"),
            ("SNAP_USER_COMMON", "/home/u/snap/alacritty/common"),
            ("GIO_MODULE_DIR", "/home/u/snap/alacritty/common/.cache/gio-modules"),
            ("XDG_CACHE_HOME", "/home/u/snap/alacritty/common/.cache"),
            ("LD_LIBRARY_PATH", "/usr/local/cuda/lib64:/snap/alacritty/180/usr/lib/dri"),
            ("XDG_DATA_DIRS", "/snap/alacritty/180/usr/share:/usr/share:/var/lib/snapd/desktop"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("ALACRITTY_WINDOW_ID", "7"),
        ]));
        assert_eq!(
            out,
            env(&[
                ("LD_LIBRARY_PATH", "/usr/local/cuda/lib64"),
                ("XDG_DATA_DIRS", "/usr/share:/var/lib/snapd/desktop"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
                ("ALACRITTY_WINDOW_ID", "7"),
            ])
        );
    }

    #[test]
    fn outside_a_snap_nothing_changes() {
        let e = env(&[("PATH", "/usr/bin:/snap/bin"), ("HOME", "/home/u")]);
        assert_eq!(outside_snap(e.clone()), e);
    }
}
