//! Thin wrappers around the `tmux` command.

use std::collections::BTreeSet;
use std::process::{Command, Output, Stdio};

use anyhow::{Result, bail};

/// tmux user option that marks a session as clawmux's.
pub const MARK_OPTION: &str = "@clawmux";

/// Variables of a running Claude session (its session and Remote Control IDs,
/// IPC sockets). Inherited by a new session, they would make it pose as the
/// caller, so neither tmux nor what it starts may get them.
pub fn inherited(name: &str) -> bool {
    name == "CLAUDECODE" || name.starts_with("CLAUDE_")
}

/// The caller's environment without Claude's session variables.
pub fn clean_env(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if let Some(key) = key.to_str()
            && inherited(key)
        {
            command.env_remove(key);
        }
    }
    command
}

/// A `tmux` command, on a separate server when `CLAWMUX_TMUX_SOCKET` names
/// one (`tmux -L`), as the tests do.
pub fn command() -> Command {
    let mut command = Command::new("tmux");
    if let Some(socket) = std::env::var_os("CLAWMUX_TMUX_SOCKET").filter(|s| !s.is_empty()) {
        command.arg("-L").arg(socket);
    }
    command
}

fn run(args: &[&str]) -> Result<Output> {
    let mut command = command();
    clean_env(&mut command).args(args).stdin(Stdio::null());
    Ok(command.output()?)
}

/// Run tmux and fail with its error message.
pub fn tmux(args: &[&str]) -> Result<String> {
    let output = run(args)?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if err.is_empty() {
            bail!("tmux {} failed", args.join(" "));
        }
        bail!("{err}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run tmux, ignoring failure; its output if it succeeded.
pub fn tmux_quiet(args: &[&str]) -> Option<String> {
    let output = run(args).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Exact-match target for a session ("=" stops tmux's prefix matching).
pub fn session(name: &str) -> String {
    format!("={name}")
}

/// The session's active pane.
pub fn pane(name: &str) -> String {
    format!("={name}:")
}

pub fn has(name: &str) -> bool {
    tmux_quiet(&["has-session", "-t", &session(name)]).is_some()
}

pub fn sessions() -> BTreeSet<String> {
    tmux_quiet(&["list-sessions", "-F", "#{session_name}"])
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The whole scrollback of the session's pane, joined lines.
pub fn capture(name: &str) -> Result<String> {
    tmux(&["capture-pane", "-p", "-J", "-t", &pane(name), "-S", "-"])
}

/// The visible screen only.
pub fn screen(name: &str) -> String {
    tmux_quiet(&["capture-pane", "-p", "-t", &pane(name)]).unwrap_or_default()
}

pub struct PaneInfo {
    pub created: i64,
    pub activity: i64,
    pub attached: u32,
    pub pid: u32,
}

pub fn info(name: &str) -> Result<PaneInfo> {
    let out = tmux(&[
        "display-message",
        "-p",
        "-t",
        &pane(name),
        "#{session_created}\t#{session_activity}\t#{session_attached}\t#{pane_pid}",
    ])?;
    let fields: Vec<&str> = out.trim_end().split('\t').collect();
    let num = |i: usize| {
        fields
            .get(i)
            .and_then(|f| f.parse::<i64>().ok())
            .unwrap_or(0)
    };
    Ok(PaneInfo {
        created: num(0),
        activity: num(1),
        attached: num(2) as u32,
        pid: num(3) as u32,
    })
}

/// Type text into a session as one bracketed paste, so newlines stay part of
/// the message instead of submitting it early; then press Enter if asked.
pub fn paste(name: &str, text: &str, enter: bool) -> Result<()> {
    let buffer = format!("clawmux-{}", std::process::id());
    let mut command = command();
    clean_env(&mut command)
        .args(["load-buffer", "-b", &buffer, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(text.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "tmux load-buffer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    tmux(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &pane(name)])?;
    if enter {
        std::thread::sleep(std::time::Duration::from_millis(400));
        tmux(&["send-keys", "-t", &pane(name), "Enter"])?;
    }
    Ok(())
}

/// The tmux session this process runs in, if any.
pub fn caller_session() -> Option<String> {
    std::env::var_os("TMUX")?;
    let target = std::env::var("TMUX_PANE").ok()?;
    let out = tmux_quiet(&["display-message", "-p", "-t", &target, "#{session_name}"])?;
    let name = out.trim().to_string();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_variables_are_inherited_ones() {
        assert!(inherited("CLAUDECODE"));
        assert!(inherited("CLAUDE_CODE_SESSION_ID"));
        assert!(!inherited("CLAUDE"));
        assert!(!inherited("PATH"));
    }
}
