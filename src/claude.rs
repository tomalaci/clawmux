//! What clawmux knows about Claude Code: its config directories, transcripts,
//! background sessions, and how to start it.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::config::{Config, NAME};
use crate::record::Record;
use crate::tmux;

/// Claude's directory name for a project: the path with every character other
/// than ASCII letters, digits and `-` replaced by `-`.
pub fn project_key(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn projects_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("projects")
}

pub fn transcript(config_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let projects = projects_dir(config_dir);
    for entry in fs::read_dir(projects).ok()?.flatten() {
        let candidate = entry.path().join(format!("{session_id}.jsonl"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The directory a conversation ran in: Claude finds it only from there.
pub fn transcript_cwd(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(value) = serde_json::from_str::<Value>(&line)
            && let Some(cwd) = value.get("cwd").and_then(Value::as_str)
        {
            return Some(cwd.to_string());
        }
    }
    None
}

/// The environment for Claude under an account.
pub fn command_env(command: &mut Command, config_dir: &Path) {
    tmux::clean_env(command);
    if !Config::is_claude_default_dir(config_dir) {
        command.env("CLAUDE_CONFIG_DIR", config_dir);
    }
}

/// Claude's background sessions (`claude agents`), live and finished.
pub fn agents(config_dir: &Path) -> Vec<Value> {
    let mut command = Command::new("claude");
    command_env(&mut command, config_dir);
    let output = command
        .args(["agents", "--json", "--all"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) => serde_json::from_slice::<Vec<Value>>(&out.stdout).unwrap_or_default(),
        Err(_) => vec![],
    }
}

/// Where Claude already uses this name: conversations titled so, and
/// background sessions. Returns (description, session ID).
pub fn names_in_use(name: &str, config_dir: &Path) -> Vec<(String, String)> {
    let mut found = vec![];
    let needle = format!("\"customTitle\":\"{name}\"");
    if let Ok(projects) = fs::read_dir(projects_dir(config_dir)) {
        for project in projects.flatten() {
            let Ok(files) = fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().is_none_or(|x| x != "jsonl") {
                    continue;
                }
                if file_contains(&path, &needle) {
                    let id = path.file_stem().unwrap().to_string_lossy().into_owned();
                    found.push((format!("transcript {id}"), id));
                }
            }
        }
    }
    for agent in agents(config_dir) {
        if agent.get("name").and_then(Value::as_str) == Some(name) {
            let id = agent.get("id").and_then(Value::as_str).unwrap_or("?");
            let session = agent.get("sessionId").and_then(Value::as_str).unwrap_or("");
            found.push((format!("background session {id}"), session.to_string()));
        }
    }
    found
}

fn file_contains(path: &Path, needle: &str) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains(needle))
}

/// The command the supervisor runs: Claude named after the session, with
/// Remote Control on, continuing the session's conversation.
pub fn command(record: &Record, config_dir: &Path) -> Vec<String> {
    let mut args = vec![
        "claude".to_string(),
        "-n".into(),
        record.name.clone(),
        "--remote-control".into(),
        record.name.clone(),
    ];
    if transcript(config_dir, &record.session_id).is_some() {
        args.extend(["--resume".into(), record.session_id.clone()]);
    } else {
        // Nothing was said yet (or the transcript is gone): start fresh, same ID.
        args.extend(["--session-id".into(), record.session_id.clone()]);
    }
    args
}

/// The version in a Nix store path such as /nix/store/<hash>-claude-code-2.1.3/...
pub fn store_version(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/nix/store/")?;
    let (hash, rest) = rest.split_once('-')?;
    if hash.len() != 32 {
        return None;
    }
    let name = rest.split('/').next()?;
    // The version is the last `-`-separated part that starts with a digit.
    let parts: Vec<&str> = name.split('-').collect();
    let start = parts
        .iter()
        .position(|p| p.starts_with(|c: char| c.is_ascii_digit()))?;
    Some(parts[start..].join("-"))
}

/// `claude --version` of an executable, as "2.1.3".
pub fn version_of(executable: &str) -> Option<String> {
    if let Some(v) = store_version(executable) {
        return Some(v);
    }
    let out = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next().map(str::to_string)
}

pub fn installed_version() -> Option<String> {
    let path = which("claude")?;
    let real = fs::canonicalize(&path).unwrap_or(path);
    version_of(&real.to_string_lossy())
}

pub fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// Hint shown when an account has no login yet.
pub fn login_hint(account: &str, config_dir: &Path) -> Option<String> {
    if config_dir.join(".credentials.json").is_file() {
        return None;
    }
    Some(format!(
        "the {account} account has no login yet: run `CLAUDE_CONFIG_DIR={} claude` and /login, \
         then `{NAME} create` again",
        config_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_keys_match_claude() {
        assert_eq!(
            project_key(Path::new("/home/me/src/my.repo_x")),
            "-home-me-src-my-repo-x"
        );
    }

    #[test]
    fn store_versions() {
        assert_eq!(
            store_version(
                "/nix/store/d1wmja2lpc9iyb5a72yj7pwnb40km77f-claude-code-2.1.346/bin/claude"
            )
            .as_deref(),
            Some("2.1.346")
        );
        assert_eq!(store_version("/usr/bin/claude"), None);
    }
}
