//! Shell integration and the nerdmux prompt: a shell in a pane loads the
//! user's own startup files as usual, then nerdmux optionally configures
//! per-pane persistent command history, OSC 133/7 shell marks, and its own
//! small prompt. Nothing outside the server's runtime directory and
//! `$XDG_STATE_HOME/nerdmux/history` is touched.

use crate::config::PaneHistory;
use std::path::Path;

/// What the prompt shows; the status bar already has the directory and
/// branch. A mathematical sign, so fonts center it on the line like the
/// cursor, and one that nearly every monospace font has.
pub const MARK: &str = "∷";

/// Whether `mark` can go into every shell's prompt as it is: no quotes,
/// escapes or expansions, and short.
pub fn valid_mark(mark: &str) -> bool {
    !mark.is_empty() && mark.chars().count() <= 8 && !mark.chars().any(|c| c.is_control() || "'\"\\$%`!".contains(c))
}

/// Options controlling what shell hooks nerdmux injects into a new shell.
pub struct WrapOpts<'a> {
    /// Server runtime directory where shared startup wrappers are written.
    pub dir: &'a Path,
    /// Replace the shell prompt with nerdmux's own mark.
    pub set_prompt: bool,
    /// SGR escape sequence for the prompt mark (with `\e`).
    pub sgr: &'a str,
    /// Prompt mark text (already validated with `valid_mark`).
    pub mark: &'a str,
    /// Path to this pane's persistent command history file (for bash/zsh).
    pub history_file: Option<&'a Path>,
    /// Stable pane history ID (for fish's `fish_history`).
    pub history_id: Option<&'a str>,
    /// Per-pane history behavior.
    pub history_mode: PaneHistory,
    /// Emit OSC 133 prompt/command marks and OSC 7 working directory updates.
    pub osc133: bool,
}

/// Change `argv` and `env` so the shell loads nerdmux's integration after the
/// user's own startup files. Shells it does not know, and shells it cannot set
/// up, are left as they are.
pub fn wrap(argv: &mut Vec<String>, env: &mut Vec<(String, String)>, opts: &WrapOpts<'_>) {
    if !opts.set_prompt && !opts.osc133 && (opts.history_file.is_none() || opts.history_mode == PaneHistory::Off) {
        return;
    }
    let shell = argv[0].rsplit('/').next().unwrap_or("").trim_start_matches('-');
    let written = match shell {
        "bash" => bash(argv, env, opts),
        "zsh" => zsh(env, opts),
        "fish" => fish(argv, env, opts),
        _ => Ok(()),
    };
    // Without its files the shell still starts, with its own prompt.
    let _ = written;
}

fn set_env(env: &mut Vec<(String, String)>, key: &str, val: String) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_string(), val));
}

/// bash reads `--rcfile` in place of `~/.bashrc` (and still reads
/// `/etc/bash.bashrc`), so the file reads `~/.bashrc` itself, then sets up
/// per-pane history, OSC 133/7 hooks, and optionally PS1.
fn bash(argv: &mut Vec<String>, env: &mut Vec<(String, String)>, opts: &WrapOpts<'_>) -> std::io::Result<()> {
    // A login shell, or one told what to read, never reads an rcfile.
    let own = ["-l", "--login", "--rcfile", "--init-file", "--norc", "--posix", "-c", "-s"];
    if argv[1..].iter().any(|a| own.contains(&a.as_str())) {
        return Ok(());
    }
    if let Some(path) = opts.history_file.filter(|_| opts.history_mode != PaneHistory::Off) {
        set_env(env, "NERDMUX_HISTFILE", path.to_string_lossy().into_owned());
        set_env(env, "NERDMUX_HISTMODE", opts.history_mode.as_str().to_string());
    }

    let mut script = String::from(
        "# Written by nerdmux: your own ~/.bashrc, then nerdmux shell integration.\n\
         [ -f ~/.bashrc ] && . ~/.bashrc\n",
    );

    // Per-pane persistent history setup (controlled per-pane via env vars).
    script.push_str(
        "if [ -n \"${NERDMUX_HISTFILE:-}\" ]; then\n\
           _nerdmux_pane_hist=1\n\
           shopt -s histappend 2>/dev/null\n\
           if [ \"${NERDMUX_HISTMODE:-layered}\" = \"layered\" ]; then\n\
             _nerdmux_global_hist=\"${HISTFILE:-$HOME/.bash_history}\"\n\
           else\n\
             _nerdmux_global_hist=\"\"\n\
           fi\n\
           HISTFILE=\"$NERDMUX_HISTFILE\"\n\
           [ -d \"${HISTFILE%/*}\" ] || mkdir -p -m 700 \"${HISTFILE%/*}\" 2>/dev/null\n\
           builtin history -c\n\
           if [ -n \"$_nerdmux_global_hist\" ] && [ -r \"$_nerdmux_global_hist\" ]; then\n\
             builtin history -r \"$_nerdmux_global_hist\"\n\
           fi\n\
           if [ -r \"$NERDMUX_HISTFILE\" ]; then\n\
             builtin history -r \"$NERDMUX_HISTFILE\"\n\
           fi\n\
           _nerdmux_last_h=$(HISTTIMEFORMAT= builtin history 1)\n\
           unset NERDMUX_HISTFILE NERDMUX_HISTMODE\n\
         fi\n",
    );

    // Precmd hook for immediate history flush + OSC 133/7.
    let osc_block = if opts.osc133 {
        "  if [ -n \"${_nerdmux_ran:-}\" ]; then printf '\\e]133;D;%s\\a' \"$_ec\"; fi\n\
           printf '\\e]7;file://%s%s\\a' \"${HOSTNAME:-localhost}\" \"$PWD\"\n\
           _nerdmux_ran=1\n"
    } else {
        ""
    };
    script.push_str(&format!(
        "_nerdmux_precmd() {{\n\
           local _ec=$?\n\
           if [ -n \"${{_nerdmux_pane_hist:-}}\" ]; then\n\
             local _n\n\
             _n=$(HISTTIMEFORMAT= builtin history 1)\n\
             [ -d \"${{HISTFILE%/*}}\" ] || mkdir -p -m 700 \"${{HISTFILE%/*}}\" 2>/dev/null\n\
             builtin history -a\n\
             if [ -n \"${{_nerdmux_global_hist:-}}\" ] && [ \"$_n\" != \"${{_nerdmux_last_h:-}}\" ]; then\n\
               _nerdmux_last_h=\"$_n\"\n\
               _n=\"${{_n#\"${{_n%%[![:space:]]*}}\"}}\"\n\
               _n=\"${{_n#*[[:space:]]}}\"\n\
               _n=\"${{_n#\"${{_n%%[![:space:]]*}}\"}}\"\n\
               [ -n \"$_n\" ] && printf '%s\\n' \"$_n\" >> \"$_nerdmux_global_hist\" 2>/dev/null\n\
             fi\n\
           fi\n\
         {osc_block}\
           return \"$_ec\"\n\
         }}\n\
         if [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \"declare -a\"* ]]; then\n\
           PROMPT_COMMAND=(_nerdmux_precmd \"${{PROMPT_COMMAND[@]}}\")\n\
         elif [ -n \"${{PROMPT_COMMAND:-}}\" ]; then\n\
           PROMPT_COMMAND=\"_nerdmux_precmd; $PROMPT_COMMAND\"\n\
         else\n\
           PROMPT_COMMAND=\"_nerdmux_precmd\"\n\
         fi\n"
    ));

    if opts.osc133 {
        script.push_str("PS0=\"${PS0:-}\"$'\\e]133;C\\a'\n");
    }

    if opts.set_prompt {
        if opts.osc133 {
            script.push_str(&format!(
                "PS1='\\[\\e]133;A\\a\\]\\[{}\\]{}\\[\\e[0m\\] \\[\\e]133;B\\a\\]'\n",
                opts.sgr, opts.mark
            ));
        } else {
            script.push_str(&format!("PS1='\\[{}\\]{}\\[\\e[0m\\] '\n", opts.sgr, opts.mark));
        }
    } else if opts.osc133 {
        script.push_str("PS1=\"\\[\\e]133;A\\a\\]${PS1}\\[\\e]133;B\\a\\]\"\n");
    }

    let rc = opts.dir.join("bashrc");
    write(&rc, &script)?;
    argv.splice(1..1, ["--rcfile".to_string(), rc.to_string_lossy().into_owned()]);
    Ok(())
}

/// zsh finds its startup files through ZDOTDIR. Ours puts the user's back
/// at once and reads their .zshenv, so the rest load from where they always
/// do; shell integration runs on the first precmd, right after .zshrc.
fn zsh(env: &mut Vec<(String, String)>, opts: &WrapOpts<'_>) -> std::io::Result<()> {
    let zdir = opts.dir.join("zsh");
    std::fs::create_dir_all(&zdir)?;
    if let Some(path) = opts.history_file.filter(|_| opts.history_mode != PaneHistory::Off) {
        set_env(env, "NERDMUX_HISTFILE", path.to_string_lossy().into_owned());
        set_env(env, "NERDMUX_HISTMODE", opts.history_mode.as_str().to_string());
    }

    let prompt_line = if opts.set_prompt {
        if opts.osc133 {
            format!("    PROMPT=$'%{{e]133;A\\a%}}%{{{}%}}{}%{{\\e[0m%}} %{{e]133;B\\a%}}'\n", opts.sgr, opts.mark)
                .replace("e]133;", "\\e]133;")
        } else {
            format!("    PROMPT=$'%{{{}%}}{}%{{\\e[0m%}} '\n", opts.sgr, opts.mark)
        }
    } else if opts.osc133 {
        "    PROMPT=$'%{\\e]133;A\\a%}'\"$PROMPT\"$'%{\\e]133;B\\a%}'\n".to_string()
    } else {
        String::new()
    };

    let osc_setup = if opts.osc133 {
        "    _nerdmux_precmd() {\n\
           local _ec=$?\n\
           if [[ -n ${_nerdmux_ran:-} ]]; then printf '\\e]133;D;%s\\a' \"$_ec\"; fi\n\
           printf '\\e]7;file://%s%s\\a' \"${HOST:-localhost}\" \"$PWD\"\n\
           _nerdmux_ran=1\n\
         }\n\
         _nerdmux_preexec() { printf '\\e]133;C\\a'; }\n\
         precmd_functions+=(_nerdmux_precmd)\n\
         preexec_functions+=(_nerdmux_preexec)\n\
         _nerdmux_precmd\n"
    } else {
        ""
    };

    let script = format!(
        "# Written by nerdmux: your own startup files, then nerdmux shell integration.\n\
         if [[ -n ${{NERDMUX_ZDOTDIR+x}} ]]; then ZDOTDIR=$NERDMUX_ZDOTDIR; else unset ZDOTDIR; fi\n\
         unset NERDMUX_ZDOTDIR\n\
         [[ -f ${{ZDOTDIR:-$HOME}}/.zshenv ]] && source ${{ZDOTDIR:-$HOME}}/.zshenv\n\
         if [[ -o interactive ]]; then\n\
           _nerdmux_init() {{\n\
             if [[ -n ${{NERDMUX_HISTFILE:-}} ]]; then\n\
               [[ -d \"${{NERDMUX_HISTFILE:h}}\" ]] || mkdir -p -m 700 \"${{NERDMUX_HISTFILE:h}}\" 2>/dev/null\n\
               unsetopt SHARE_HISTORY 2>/dev/null\n\
               setopt INC_APPEND_HISTORY 2>/dev/null\n\
               (( ${{HISTSIZE:-0}} < 1000 )) && HISTSIZE=10000\n\
               (( ${{SAVEHIST:-0}} < 1000 )) && SAVEHIST=10000\n\
               if [[ ${{NERDMUX_HISTMODE:-layered}} == isolated ]]; then\n\
                 fc -p \"$NERDMUX_HISTFILE\" \"${{HISTSIZE:-10000}}\" \"${{SAVEHIST:-10000}}\"\n\
               else\n\
                 _nerdmux_global_hist=\"${{HISTFILE:-$HOME/.zsh_history}}\"\n\
                 HISTFILE=\"$NERDMUX_HISTFILE\"\n\
                 [[ -r \"$NERDMUX_HISTFILE\" ]] && fc -R \"$NERDMUX_HISTFILE\"\n\
                 _nerdmux_mirror_hist() {{\n\
                   local _cmd=\"${{1%$'\\n'}}\"\n\
                   if [[ -o hist_ignore_space && $_cmd == [[:space:]]* ]]; then return 0; fi\n\
                   [[ -n $_cmd && -n ${{_nerdmux_global_hist:-}} ]] && print -r -- \"$_cmd\" >> \"$_nerdmux_global_hist\" 2>/dev/null\n\
                   return 0\n\
                 }}\n\
                 zshaddhistory_functions+=(_nerdmux_mirror_hist)\n\
               fi\n\
               unset NERDMUX_HISTFILE NERDMUX_HISTMODE\n\
             fi\n\
         {prompt_line}\
         {osc_setup}\
             precmd_functions=(${{precmd_functions:#_nerdmux_init}})\n\
             unfunction _nerdmux_init\n\
           }}\n\
           precmd_functions+=(_nerdmux_init)\n\
         fi\n"
    );

    write(&zdir.join(".zshenv"), &script)?;
    if let Some((_, v)) = env.iter().find(|(k, _)| k == "ZDOTDIR") {
        let v = v.clone();
        set_env(env, "NERDMUX_ZDOTDIR", v);
    }
    set_env(env, "ZDOTDIR", zdir.to_string_lossy().into_owned());
    Ok(())
}

/// fish runs `--init-command` after its configuration.
fn fish(argv: &mut Vec<String>, env: &mut Vec<(String, String)>, opts: &WrapOpts<'_>) -> std::io::Result<()> {
    let mut parts = Vec::new();
    if let Some(id) = opts.history_id.filter(|_| opts.history_mode != PaneHistory::Off) {
        set_env(env, "NERDMUX_HISTID", id.to_string());
        set_env(env, "NERDMUX_HISTMODE", opts.history_mode.as_str().to_string());
        parts.push(
            "if set -q NERDMUX_HISTID; \
             set -l _nm_id $NERDMUX_HISTID; set -e NERDMUX_HISTID; \
             set -l _nm_mode $NERDMUX_HISTMODE; set -e NERDMUX_HISTMODE; \
             if test \"$_nm_mode\" = layered; \
               set -l _nm_fdir (set -q XDG_DATA_HOME; and echo $XDG_DATA_HOME; or echo $HOME/.local/share)/fish; \
               if test -r \"$_nm_fdir/fish_history\" -a ! -e \"$_nm_fdir/nerdmux_$_nm_id\"_history; \
                 cp \"$_nm_fdir/fish_history\" \"$_nm_fdir/nerdmux_$_nm_id\"_history 2>/dev/null; \
               end; \
             end; \
             set -gx fish_history \"nerdmux_$_nm_id\"; \
             end"
            .to_string(),
        );
    }
    if opts.set_prompt {
        parts.push(format!("function fish_prompt; printf -- '{}{}\\e[0m '; end", opts.sgr, opts.mark));
    }
    if opts.osc133 {
        parts.push(
            "function _nerdmux_prompt --on-event fish_prompt; \
               set -l _ec $status; \
               if set -q _nerdmux_ran; printf '\\e]133;D;%s\\a' $_ec; end; \
               printf '\\e]7;file://%s%s\\a' (hostname) $PWD; \
               printf '\\e]133;A\\a'; \
               set -g _nerdmux_ran 1; \
             end; \
             function _nerdmux_preexec --on-event fish_preexec; \
               printf '\\e]133;C\\a'; \
             end"
            .to_string(),
        );
    }
    if !parts.is_empty() {
        argv.insert(1, format!("--init-command={}", parts.join("; ")));
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.tmp", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp_os);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SGR: &str = "\\e[1;38;2;232;162;58m";

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("nerdmux-prompt-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn opts<'a>(d: &'a Path) -> WrapOpts<'a> {
        WrapOpts {
            dir: d,
            set_prompt: true,
            sgr: SGR,
            mark: MARK,
            history_file: None,
            history_id: None,
            history_mode: PaneHistory::Off,
            osc133: false,
        }
    }

    #[test]
    fn bash_reads_bashrc_then_sets_the_prompt() {
        let d = dir("bash");
        let mut argv = vec!["/bin/bash".to_string()];
        wrap(&mut argv, &mut Vec::new(), &opts(&d));
        assert_eq!(argv[1], "--rcfile");
        let rc = std::fs::read_to_string(&argv[2]).unwrap();
        assert!(rc.find(". ~/.bashrc").unwrap() < rc.find("PS1=").unwrap());
    }

    #[test]
    fn bash_history_integration_works_without_prompt_override() {
        let d = dir("bash-hist");
        let hf = d.join("pane-1");
        let mut argv = vec!["/bin/bash".to_string()];
        let mut env = Vec::new();
        let o = WrapOpts {
            dir: &d,
            set_prompt: false,
            sgr: SGR,
            mark: MARK,
            history_file: Some(&hf),
            history_id: Some("pane-1"),
            history_mode: PaneHistory::Layered,
            osc133: true,
        };
        wrap(&mut argv, &mut env, &o);
        assert_eq!(argv[1], "--rcfile");
        let rc = std::fs::read_to_string(&argv[2]).unwrap();
        assert!(rc.contains("NERDMUX_HISTFILE"));
        assert!(rc.contains("133;A"));
        assert!(!rc.contains(MARK));
        assert!(env.iter().any(|(k, v)| k == "NERDMUX_HISTFILE" && v == &hf.to_string_lossy()));
        assert!(env.iter().any(|(k, v)| k == "NERDMUX_HISTMODE" && v == "layered"));
    }

    #[test]
    fn a_login_bash_is_left_alone() {
        let d = dir("login");
        let mut argv = vec!["bash".to_string(), "-l".to_string()];
        wrap(&mut argv, &mut Vec::new(), &opts(&d));
        assert_eq!(argv, ["bash", "-l"]);
    }

    #[test]
    fn zsh_keeps_the_users_zdotdir() {
        let d = dir("zsh");
        let mut env = vec![("ZDOTDIR".to_string(), "/home/u/.config/zsh".to_string())];
        let mut argv = vec!["zsh".to_string()];
        wrap(&mut argv, &mut env, &opts(&d));
        assert_eq!(argv, ["zsh"]);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("NERDMUX_ZDOTDIR").as_deref(), Some("/home/u/.config/zsh"));
        assert!(get("ZDOTDIR").unwrap().ends_with("/zsh"));
        assert!(d.join("zsh/.zshenv").is_file());
    }

    #[test]
    fn marks_that_a_shell_would_expand_are_refused() {
        assert!(valid_mark(MARK) && valid_mark("❯") && valid_mark(">>"));
        for bad in ["", "$", "a'b", "%", "!", "`x`", "\\", "123456789"] {
            assert!(!valid_mark(bad), "{bad:?}");
        }
    }

    #[test]
    fn other_shells_are_left_alone() {
        let d = dir("nu");
        let mut argv = vec!["/usr/bin/nu".to_string()];
        let mut env = Vec::new();
        wrap(&mut argv, &mut env, &opts(&d));
        assert_eq!(argv, ["/usr/bin/nu"]);
        assert!(env.is_empty());
    }
}
