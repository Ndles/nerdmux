//! Snapshots of the sessions, kept on disk so they can come back after a
//! crash or a reboot.
//!
//! The server rewrites the snapshot of its sessions while it runs and
//! deletes it when it ends cleanly. One left behind at start-up means the
//! last server did not end cleanly: it becomes the restorable snapshot,
//! which is offered until it is restored or replaced by the next one.
//!
//! What is saved: session and window names, the split layout, which pane
//! and window had the focus, each pane's directory, the program running in
//! it and the last lines of its text. The sessions' environment is not
//! saved, since it may hold secrets; restored sessions take the environment
//! of the client that restores them.

use crate::status;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::Term;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Bumped when the format changes in a way older servers cannot read.
pub const VERSION: u32 = 1;

/// Lines of text kept per pane, screen included.
pub const TEXT_LINES: usize = 1000;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub version: u32,
    /// When it was written, in seconds since the Unix epoch.
    pub saved: u64,
    #[serde(default)]
    pub sessions: Vec<SavedSession>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SavedSession {
    pub name: String,
    /// Index of the window that had the focus.
    pub active: usize,
    pub windows: Vec<SavedWindow>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SavedWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Index, in layout order, of the pane that had the focus.
    pub active: usize,
    #[serde(default)]
    pub zoomed: bool,
    pub layout: SavedNode,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedNode {
    Pane(SavedPane),
    Split {
        /// `"right"`: `a` left of `b`; `"down"`: `a` above `b`.
        split: String,
        ratio: f32,
        a: Box<SavedNode>,
        b: Box<SavedNode>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct SavedPane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The program in the foreground, with its arguments; empty when the
    /// shell itself was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The pane's last lines, with their colors as escape sequences.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Stable identifier for this pane's persistent shell command history file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
}

impl SavedNode {
    pub fn panes(&self) -> Vec<&SavedPane> {
        match self {
            SavedNode::Pane(p) => vec![p],
            SavedNode::Split { a, b, .. } => {
                let mut v = a.panes();
                v.extend(b.panes());
                v
            }
        }
    }
}

impl Snapshot {
    /// All pane history IDs referenced by this snapshot.
    pub fn history_ids(&self) -> std::collections::HashSet<String> {
        let mut ids = std::collections::HashSet::new();
        for s in &self.sessions {
            for w in &s.windows {
                for p in w.layout.panes() {
                    if let Some(id) = &p.history_id {
                        ids.insert(id.clone());
                    }
                }
            }
        }
        ids
    }
}

impl SavedSession {
    /// "2 windows, 3 panes", for the restore picker.
    pub fn summary(&self) -> String {
        let panes: usize = self.windows.iter().map(|w| w.layout.panes().len()).sum();
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        format!("{}, {}", plural(self.windows.len(), "window"), plural(panes, "pane"))
    }

    /// Directory of the pane that had the focus.
    pub fn place(&self) -> Option<&str> {
        let w = self.windows.get(self.active).or(self.windows.first())?;
        let panes = w.layout.panes();
        panes.get(w.active).or(panes.first())?.cwd.as_deref()
    }
}

// ===== pane text ============================================================

/// Maximum bytes of captured text stored per pane in a snapshot.
const MAX_PANE_BYTES: usize = 256 * 1024;

/// The last `TEXT_LINES` lines of the pane's normal screen, up to but not
/// including the cursor's line (the live prompt, which the new shell draws
/// again). Wrapped rows are joined, so the text reflows at a new width.
pub fn pane_text<T>(term: &Term<T>) -> String {
    let grid = term.grid();
    let cols = grid.columns();
    if cols == 0 {
        return String::new();
    }
    let cursor = grid.cursor.point.line.0;
    let top = (cursor - TEXT_LINES as i32).max(grid.topmost_line().0);
    if top >= cursor {
        return String::new();
    }

    let row_has_text = |y: i32| {
        let row = &grid[Line(y)];
        (0..cols).any(|x| {
            let c = &row[Column(x)];
            !c.flags.contains(Flags::WIDE_CHAR_SPACER) && c.c != ' ' && !c.c.is_control()
        })
    };
    let row_wrapped = |y: i32| grid[Line(y)][Column(cols - 1)].flags.contains(Flags::WRAPLINE);

    // Find the first and last non-empty rows before emitting SGR so stripped
    // leading colored blank lines cannot leak SGR state into the first kept row.
    let mut last = cursor;
    while last > top && !row_wrapped(last - 1) && !row_has_text(last - 1) {
        last -= 1;
    }
    let Some(first) = (top..last).find(|&y| row_has_text(y)) else {
        return String::new();
    };

    let mut out = String::new();
    let mut style: Option<String> = None;
    for y in first..last {
        let row = &grid[Line(y)];
        let wrapped = row_wrapped(y);
        // Trailing blanks in the default style are not worth keeping.
        let end = (0..cols)
            .rev()
            .find(|x| {
                let c = &row[Column(*x)];
                c.c != ' ' || status::sgr(c) != "0"
            })
            .map_or(0, |x| x + 1);
        let width = if wrapped { cols } else { end };
        let mut line = String::new();
        for x in 0..width {
            let cell: &Cell = &row[Column(x)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let sgr = status::sgr(cell);
            if style.as_deref() != Some(sgr.as_str()) {
                line.push_str(&format!("\x1b[{sgr}m"));
                style = Some(sgr);
            }
            line.push(if cell.c.is_control() { ' ' } else { cell.c });
            if let Some(extra) = cell.zerowidth() {
                line.extend(extra.iter().filter(|c| !c.is_control()));
            }
        }
        if !wrapped {
            line.push_str("\r\n");
        }
        if out.len() + line.len() > MAX_PANE_BYTES {
            break;
        }
        out.push_str(&line);
    }
    if style.is_some() {
        out.push_str("\x1b[0m");
    }
    out
}

// ===== programs =============================================================

/// Programs that are safe to start again: viewers, editors and monitors
/// that change nothing by starting.
const SAFE: &[&str] = &[
    "vim",
    "nvim",
    "vi",
    "view",
    "nano",
    "micro",
    "hx",
    "helix",
    "kak",
    "emacs",
    "less",
    "more",
    "most",
    "man",
    "top",
    "htop",
    "btop",
    "atop",
    "nvtop",
    "glances",
    "lazygit",
    "lazydocker",
    "tig",
    "gitui",
    "yazi",
    "ranger",
    "nnn",
    "lf",
    "mc",
    "k9s",
    "tail",
    "journalctl",
];

/// Flags that cause editors or pagers to execute arbitrary commands on startup.
const EXEC_FLAGS: &[&str] = &[
    "-c",
    "--cmd",
    "-S",
    "-e",
    "--eval",
    "--execute",
    "-f",
    "--funcall",
    "--load",
    "--script",
    "--batch",
    "-P",
    "--pager",
    "-u",
];

/// Whether `command` may run again on restore, given the user's extra
/// programs. Only the program's name counts, never its path, and commands
/// carrying control characters or arbitrary-command flags are left for the
/// user to review at the prompt.
pub fn safe_to_rerun(command: &[String], extra: &[String]) -> bool {
    let Some(program) = command.first() else { return false };
    let name = program.rsplit('/').next().unwrap_or(program);
    if !(SAFE.contains(&name) || extra.iter().any(|e| e == name)) {
        return false;
    }
    if command.iter().any(|a| a.chars().any(|c| c.is_control())) {
        return false;
    }
    for arg in &command[1..] {
        if arg == "--" {
            break;
        }
        if EXEC_FLAGS.iter().any(|f| arg == f || arg.starts_with(&format!("{f}="))) {
            return false;
        }
        if arg.starts_with('+') && matches!(name, "vim" | "nvim" | "vi" | "view" | "less") {
            return false;
        }
    }
    true
}

/// `args` as a command line a POSIX shell reads back as the same words.
/// Control characters are stripped so typing the line into a PTY can never
/// submit a premature Enter or send control signals.
pub fn shell_words(args: &[String]) -> String {
    args.iter()
        .map(|raw| {
            let a: String = raw.chars().filter(|c| !c.is_control()).collect();
            let safe = !a.is_empty()
                && a.chars().all(|c| c.is_ascii_alphanumeric() || "_-./=:@%+,~".contains(c))
                && !a.starts_with('~');
            if safe {
                a
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ===== files ================================================================

/// Where snapshots live: `$XDG_STATE_HOME/nerdmux`, by default
/// `~/.local/state/nerdmux`.
pub fn dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".local/state"))
    })?;
    Some(state.join("nerdmux"))
}

fn socket_key(socket: &str) -> String {
    socket
        .trim_start_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect()
}

/// Where per-pane shell command history files live for `socket`:
/// `$XDG_STATE_HOME/nerdmux/<socket-key>.history`.
/// Scoped per socket so separate servers (e.g. `plain.sock` or `-S`) never
/// prune each other's pane history.
pub fn history_dir(socket: &str) -> Option<PathBuf> {
    Some(dir()?.join(format!("{}.history", socket_key(socket))))
}

/// Whether `id` is a safe filename component for a pane history file.
pub fn valid_history_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Generate a fresh, collision-resistant history ID for a pane.
pub fn new_history_id(pane_id: u32) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0u128, |d| d.as_nanos());
    format!("{:x}-{:x}-{pane_id}", nanos, std::process::id())
}

/// Path to the history file for `id` under `socket`, ensuring the parent
/// directory exists with `0700` permissions when `create_dir` is true.
pub fn history_path(socket: &str, id: &str, create_dir: bool) -> Option<PathBuf> {
    if !valid_history_id(id) {
        return None;
    }
    let dir = history_dir(socket)?;
    if create_dir {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    }
    Some(dir.join(id))
}

/// Remove any per-pane history file for `socket` not in `keep`, and delete the
/// directory itself if it becomes empty and `remove_empty_dir` is true.
pub fn prune_history(socket: &str, keep: &std::collections::HashSet<String>, remove_empty_dir: bool) {
    let Some(dir) = history_dir(socket) else { return };
    let Ok(entries) = fs::read_dir(&dir) else { return };
    let mut remaining = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let kept = name.to_str().is_some_and(|s| keep.contains(s));
        if !kept {
            let _ = fs::remove_file(entry.path());
        } else {
            remaining += 1;
        }
    }
    if remove_empty_dir && remaining == 0 {
        let _ = fs::remove_dir(&dir);
    }
}

/// The snapshot files of the server at `socket`: the live one, its previous
/// backup (for power-loss resilience), and the restorable one. Named after the
/// whole socket path, so servers on different sockets keep their own.
pub fn paths(socket: &str) -> Option<(PathBuf, PathBuf)> {
    let key = socket_key(socket);
    let dir = dir()?;
    Some((dir.join(format!("{key}.toml")), dir.join(format!("{key}.restorable.toml"))))
}

/// The previous-generation backup of a live snapshot path (`<live>.prev.toml`).
pub fn prev_path(live: &Path) -> PathBuf {
    live.with_extension("prev.toml")
}

/// Write `snap` to `live`, keeping the previous copy at `prev_path(live)` as a
/// fallback in case a crash happens mid-write or leaves an empty snapshot.
pub fn save_live(live: &Path, snap: &Snapshot) -> std::io::Result<()> {
    if live.exists() {
        let _ = fs::copy(live, prev_path(live));
    }
    save(live, snap)
}

/// Write `snap` to `path` so that the file is either the old one or the new
/// one, even across a power loss. Only the user can read it.
pub fn save(path: &Path, snap: &Snapshot) -> std::io::Result<()> {
    let text = toml_edit::ser::to_string_pretty(snap).map_err(std::io::Error::other)?;
    let dir = path.parent().ok_or_else(|| std::io::Error::other("no directory"))?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Read the snapshot at `path`. A file that cannot be read as one is moved
/// aside (to `*.bad`) so it is not tried again.
pub fn load(path: &Path) -> Option<Snapshot> {
    let text = fs::read_to_string(path).ok()?;
    match toml_edit::de::from_str::<Snapshot>(&text) {
        Ok(s) if s.version <= VERSION => Some(s),
        Ok(s) => {
            eprintln!("nerdmux: {} is from a newer version ({}); left alone", path.display(), s.version);
            None
        }
        Err(e) => {
            eprintln!("nerdmux: cannot read {}: {}", path.display(), e.message());
            let _ = fs::rename(path, path.with_extension("bad"));
            None
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct Size(usize, usize);
    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn term(cols: usize, rows: usize, output: &str) -> Term<VoidListener> {
        let mut t = Term::new(Config::default(), &Size(cols, rows), VoidListener);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut t, output.as_bytes());
        t
    }

    #[test]
    fn text_keeps_colors_joins_wrapped_rows_and_leaves_out_the_prompt() {
        let t = term(10, 6, "\r\n\x1b[31mred\x1b[0m plain\r\n0123456789abc\r\n$ ");
        assert_eq!(pane_text(&t), "\x1b[0;31mred\x1b[0m plain\r\n0123456789abc\r\n\x1b[0m");
        // Replaying it at another width gives the same text, reflowed.
        let again = term(5, 6, &pane_text(&t));
        assert_eq!(again.grid()[Line(2)][Column(4)].c, '4');
        assert_eq!(pane_text(&term(10, 4, "$ ")), "");
    }

    #[test]
    fn only_known_programs_run_again() {
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(safe_to_rerun(&words("/usr/bin/nvim app.py"), &[]));
        assert!(safe_to_rerun(&words("btop"), &[]));
        assert!(!safe_to_rerun(&words("ssh prod"), &[]));
        assert!(!safe_to_rerun(&words("python3 app.py"), &[]));
        assert!(safe_to_rerun(&words("k8s-tool x"), &["k8s-tool".into()]));
        assert!(!safe_to_rerun(&[], &[]));
        // Arbitrary-command flags are not auto-run.
        assert!(!safe_to_rerun(&words("nvim -c !id app.py"), &[]));
        assert!(!safe_to_rerun(&words("vim +!id app.py"), &[]));
        assert!(!safe_to_rerun(&words("emacs --eval (shell-command)"), &[]));
        assert!(!safe_to_rerun(&["nvim".into(), "a\rb".into()], &[]));
    }

    #[test]
    fn quotes_what_the_shell_would_split() {
        let args: Vec<String> = ["nvim", "my file.txt", "it's", "a/b-c.rs", "$HOME", ""].map(String::from).to_vec();
        assert_eq!(shell_words(&args), r"nvim 'my file.txt' 'it'\''s' a/b-c.rs '$HOME' ''");
        // Control characters are stripped so restored lines cannot inject Enter.
        let nasty: Vec<String> = ["echo", "a\rrm -rf /\n"].map(String::from).to_vec();
        let out = shell_words(&nasty);
        assert!(!out.contains('\r') && !out.contains('\n'), "{out:?}");
    }

    #[test]
    fn snapshots_round_trip_through_the_file() {
        let pane = |cwd: &str, cmd: &[&str]| {
            SavedNode::Pane(SavedPane {
                cwd: Some(cwd.into()),
                command: cmd.iter().map(|s| s.to_string()).collect(),
                text: "\x1b[0;31mred\x1b[0m\r\nplain \"quoted\"\r\n".into(),
                history_id: None,
            })
        };
        let snap = Snapshot {
            version: VERSION,
            saved: 1_760_000_000,
            sessions: vec![SavedSession {
                name: "web".into(),
                active: 1,
                windows: vec![
                    SavedWindow { name: Some("edit".into()), active: 0, zoomed: true, layout: pane("/srv", &["nvim"]) },
                    SavedWindow {
                        name: None,
                        active: 1,
                        zoomed: false,
                        layout: SavedNode::Split {
                            split: "right".into(),
                            ratio: 0.4,
                            a: Box::new(pane("/a", &[])),
                            b: Box::new(pane("/b", &["less", "x y"])),
                        },
                    },
                ],
            }],
        };
        let dir = std::env::temp_dir().join(format!("nerdmux-snap-{}", std::process::id()));
        let path = dir.join("s.toml");
        save(&path, &snap).unwrap();
        assert_eq!(load(&path), Some(snap.clone()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(snap.sessions[0].summary(), "2 windows, 3 panes");
        assert_eq!(snap.sessions[0].place(), Some("/b"));
        // A damaged file is set aside, not read again.
        fs::write(&path, "sessions = 3").unwrap();
        assert_eq!(load(&path), None);
        assert!(path.with_extension("bad").exists() && !path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
