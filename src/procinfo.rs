//! Small per-OS helpers for asking about another process.

use std::path::PathBuf;

/// Short name of the program running as `pid` (`vim`, `zsh`, ...).
#[cfg(target_os = "linux")]
pub fn name(pid: i32) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Current working directory of `pid`.
#[cfg(target_os = "linux")]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The arguments `pid` was started with, program first.
#[cfg(target_os = "linux")]
pub fn cmdline(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> =
        raw.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    (!args.is_empty()).then_some(args)
}

/// How many processes of process group `pgid` the process `parent`
/// started itself. More than one is a pipeline (`make | less`); helpers a
/// program starts, such as an editor's language servers, do not count.
#[cfg(target_os = "linux")]
pub fn group_children(pgid: i32, parent: i32) -> usize {
    let Ok(dir) = std::fs::read_dir("/proc") else { return 0 };
    dir.filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter(|stat| {
            // `pid (comm) state ppid pgrp ...`; comm may contain anything.
            let after = stat.rfind(')').map_or("", |i| &stat[i + 1..]);
            let mut fields = after.split_whitespace().skip(1).map(|f| f.parse::<i32>().ok());
            let (ppid, pgrp) = (fields.next().flatten(), fields.next().flatten());
            ppid == Some(parent) && pgrp == Some(pgid)
        })
        .count()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cmdline(_pid: i32) -> Option<Vec<String>> {
    None
}

#[cfg(not(target_os = "linux"))]
pub fn group_children(_pgid: i32, _parent: i32) -> usize {
    0
}

/// The arguments `pid` was started with, program first, via `KERN_PROCARGS2`.
#[cfg(target_os = "macos")]
pub fn cmdline(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: querying the required buffer size with a null output pointer.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0
        || size < 4
    {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has `size` writable bytes.
    if unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut size, std::ptr::null_mut(), 0)
    } != 0
        || size < 4
    {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    // Layout: [argc: i32][exec_path\0][\0 padding...][argv[0]\0][argv[1]\0]...
    let mut i = 4;
    while i < buf.len() && buf[i] != 0 {
        i += 1;
    }
    while i < buf.len() && buf[i] == 0 {
        i += 1;
    }
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if i >= buf.len() {
            break;
        }
        let start = i;
        while i < buf.len() && buf[i] != 0 {
            i += 1;
        }
        args.push(String::from_utf8_lossy(&buf[start..i]).into_owned());
        i += 1;
    }
    (!args.is_empty()).then_some(args)
}

#[cfg(target_os = "macos")]
pub fn name(pid: i32) -> Option<String> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is valid for `buf.len()` bytes for the duration of the call.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let path = std::str::from_utf8(&buf[..n as usize]).ok()?;
    let base = path.rsplit('/').next()?;
    (!base.is_empty()).then(|| base.to_string())
}

#[cfg(target_os = "macos")]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let size = std::mem::size_of::<libc::proc_vnodepathinfo>();
    // SAFETY: the struct is plain data, so all-zero is a valid value, and the
    // kernel writes at most `size` bytes into it.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut libc::proc_vnodepathinfo as *mut libc::c_void,
            size as libc::c_int,
        )
    };
    if n <= 0 || (n as usize) < size {
        return None;
    }
    // `vip_path` is declared as [[c_char; 32]; 32]; it is one 1024-byte C string.
    let raw = &info.pvi_cdir.vip_path;
    // SAFETY: `raw` is 32 * 32 contiguous bytes inside `info`.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(raw.as_ptr() as *const u8, 32 * 32) };
    let len = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (len > 0).then(|| PathBuf::from(OsStr::from_bytes(&bytes[..len])))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn name(_pid: i32) -> Option<String> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cwd(_pid: i32) -> Option<PathBuf> {
    None
}

/// The git branch checked out in the repository containing `dir`: the
/// branch name, or a short commit id when the head is detached.
pub fn git_branch(dir: &std::path::Path) -> Option<String> {
    let mut at = Some(dir);
    while let Some(d) = at {
        let dot_git = d.join(".git");
        let git_dir = if dot_git.is_dir() {
            Some(dot_git)
        } else if dot_git.is_file() {
            // Worktrees and submodules: ".git" is a file naming the real directory.
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let path = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
            Some(if path.is_absolute() { path } else { d.join(path) })
        } else {
            None
        };
        if let Some(git_dir) = git_dir {
            let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
            let head = head.trim();
            if head.is_empty() {
                return None;
            }
            return Some(match head.strip_prefix("ref: ") {
                Some(r) => r.strip_prefix("refs/heads/").unwrap_or(r).to_string(),
                None => head.chars().take(7).collect(),
            });
        }
        at = d.parent();
    }
    None
}

/// Recognize an AI coding agent from a process's short name (`comm`) and
/// command line (`argv`), matching against the configured `agents` list.
/// Handles native binaries, versioned launchers (e.g. `.../claude/versions/2.x`),
/// and Node/Python/Bun-wrapped CLIs without false-matching arguments to editors.
pub fn detect_agent(comm: Option<&str>, cmdline: Option<&[String]>, agents: &[String]) -> Option<String> {
    if agents.is_empty() {
        return None;
    }
    let matches_token = |token: &str, agent: &str| -> bool {
        let low = token.to_ascii_lowercase();
        low == agent
            || low.starts_with(&format!("{agent}-"))
            || (agent == "agy" && (low == "antigravity" || low == "antigravity-cli"))
    };
    fn basename(s: &str) -> &str {
        s.rsplit(['/', '\\']).next().unwrap_or(s)
    }
    if let Some(c) = comm {
        for agent in agents {
            if matches_token(c, agent) {
                return Some(agent.clone());
            }
        }
    }
    let args = cmdline?;
    let argv0 = args.first()?;
    let bin0 = basename(argv0);
    for agent in agents {
        if matches_token(bin0, agent) {
            return Some(agent.clone());
        }
        // Versioned installs like `~/.local/share/claude/versions/2.1.75`.
        let lower0 = argv0.to_ascii_lowercase();
        if lower0.contains(&format!("/{agent}/versions/")) || lower0.contains(&format!("/{agent}-")) {
            return Some(agent.clone());
        }
    }
    // Interpreted CLIs (`node .../claude`, `python3 .../aider`, `bun ...`).
    let runtime = matches!(
        bin0.to_ascii_lowercase().as_str(),
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3" | "uv" | "npx" | "tsx" | "ruby" | "env"
    );
    if runtime {
        for arg in args.iter().skip(1).take(3) {
            if arg.starts_with('-') {
                continue;
            }
            let b = basename(arg);
            let lower = arg.to_ascii_lowercase();
            for agent in agents {
                if matches_token(b, agent)
                    || (lower.contains("node_modules")
                        && (lower.contains(&format!("/{agent}/")) || lower.contains(&format!("/{agent}-"))))
                {
                    return Some(agent.clone());
                }
            }
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_native_versioned_and_wrapped_agents() {
        let agents: Vec<String> = ["claude", "agy", "codex", "gemini", "aider"].into_iter().map(String::from).collect();
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert_eq!(detect_agent(Some("claude"), None, &agents).as_deref(), Some("claude"));
        assert_eq!(detect_agent(Some("agy"), None, &agents).as_deref(), Some("agy"));
        assert_eq!(
            detect_agent(Some("2.1.75"), Some(&s(&["/home/u/.local/share/claude/versions/2.1.75"])), &agents)
                .as_deref(),
            Some("claude")
        );
        assert_eq!(
            detect_agent(Some("node"), Some(&s(&["node", "/usr/local/bin/claude", "--resume"])), &agents).as_deref(),
            Some("claude")
        );
        assert_eq!(
            detect_agent(
                Some("node"),
                Some(&s(&["node", "/opt/lib/node_modules/@anthropic-ai/claude-code/cli.js"])),
                &agents
            )
            .as_deref(),
            Some("claude")
        );
        assert_eq!(
            detect_agent(Some("python3"), Some(&s(&["python3", "/usr/bin/aider"])), &agents).as_deref(),
            Some("aider")
        );
        // Editing a file inside a directory named `claude` must NOT trigger detection.
        assert_eq!(detect_agent(Some("nvim"), Some(&s(&["nvim", "/home/u/claude/notes.md"])), &agents), None);
        assert_eq!(detect_agent(Some("bash"), Some(&s(&["bash"])), &agents), None);
    }

    #[test]
    fn finds_the_branch_from_a_subdirectory() {
        let root = std::env::temp_dir().join(format!("nerdmux-git-{}", std::process::id()));
        let sub = root.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(git_branch(&sub).as_deref(), Some("feature/x"));
        std::fs::write(root.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(&root).as_deref(), Some("0123456"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
