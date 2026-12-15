//! A session's conversation, read from Claude's transcript: the messages
//! people and other sessions sent, and Claude's replies, without tool calls,
//! tool output or thinking.

use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Local};
use serde::Serialize;
use serde_json::Value;

use crate::claude;
use crate::config::Config;
use crate::record::Record;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    /// `user`, `claude`, or where a message came from (`peer`, `task`).
    pub from: String,
    pub at: Option<String>,
    pub text: String,
}

fn text_blocks(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// The message a transcript line holds, if it is one worth showing.
pub fn parse_line(line: &str) -> Option<Message> {
    let entry: Value = serde_json::from_str(line).ok()?;
    if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let kind = entry.get("type")?.as_str()?;
    let content = entry.get("message")?.get("content")?;
    let at = entry
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::to_string);
    let origin = entry
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str);
    let from = match kind {
        "assistant" => "claude".to_string(),
        "user" => {
            if content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            }) {
                return None;
            }
            match origin {
                Some("human") => "user".into(),
                Some("peer") => {
                    let name = entry["origin"]
                        .get("fromName")
                        .or(entry["origin"].get("from"));
                    match name.and_then(Value::as_str) {
                        Some(n) => format!("peer {n}"),
                        None => "peer".into(),
                    }
                }
                Some("task-notification") => "task".into(),
                Some(other) => other.to_string(),
                // Older transcripts have no origin: meta entries are Claude Code's own.
                None if entry.get("isMeta").and_then(Value::as_bool) == Some(true) => return None,
                None => "user".into(),
            }
        }
        _ => return None,
    };
    let text = text_blocks(content)?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(Message {
        from,
        at,
        text: text.to_string(),
    })
}

fn local_time(at: &Option<String>) -> String {
    at.as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn print(message: &Message, as_json: bool) {
    if as_json {
        println!("{}", serde_json::to_string(message).unwrap_or_default());
    } else {
        println!("── {} · {}", message.from, local_time(&message.at));
        println!("{}\n", message.text);
    }
}

/// Every message in a transcript, and the byte offset reading stopped at.
fn read_from(path: &Path, offset: u64) -> Result<(Vec<Message>, u64)> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut messages = vec![];
    let mut position = offset;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        // Stop before a line Claude is still writing.
        if read == 0 || !line.ends_with('\n') {
            break;
        }
        position += read as u64;
        if let Some(m) = parse_line(&line) {
            messages.push(m);
        }
    }
    Ok((messages, position))
}

pub fn cmd_messages(
    config: &Config,
    name: &str,
    count: usize,
    follow: bool,
    as_json: bool,
) -> Result<()> {
    let record = Record::load(name)?;
    let config_dir = config.account_dir(&record.account)?;
    let mut path = claude::transcript(&config_dir, &record.session_id);
    if path.is_none() && !follow {
        bail!("{name} has no conversation yet");
    }
    let mut offset = 0;
    if let Some(p) = &path {
        let (messages, end) = read_from(p, 0)?;
        for m in &messages[messages.len().saturating_sub(count)..] {
            print(m, as_json);
        }
        offset = end;
    }
    if !follow {
        return Ok(());
    }
    loop {
        sleep(Duration::from_millis(700));
        if path.is_none() {
            path = claude::transcript(&config_dir, &record.session_id);
            continue;
        }
        let p = path.as_ref().unwrap();
        let len = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if len < offset {
            offset = 0; // rewritten
        }
        if len > offset {
            let (messages, end) = read_from(p, offset)?;
            for m in &messages {
                print(m, as_json);
            }
            offset = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_and_claude_messages() {
        let user = r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-12-15T10:00:00Z","message":{"role":"user","content":"hello there"}}"#;
        let m = parse_line(user).unwrap();
        assert_eq!((m.from.as_str(), m.text.as_str()), ("user", "hello there"));
        let reply = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"Hi."},{"type":"tool_use","name":"Bash"}]}}"#;
        assert_eq!(parse_line(reply).unwrap().text, "Hi.");
    }

    #[test]
    fn skips_tools_thinking_meta_and_sidechains() {
        for line in [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"out"}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"<system-reminder>x"}}"#,
            r#"{"type":"user","isSidechain":true,"message":{"content":"sub"}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"summary"}}"#,
            r#"{"type":"custom-title","customTitle":"x"}"#,
            "not json",
        ] {
            assert_eq!(parse_line(line), None, "{line}");
        }
    }

    #[test]
    fn peer_messages_name_their_sender() {
        let line = r#"{"type":"user","isMeta":true,"origin":{"kind":"peer","from":"bridge:session_1","fromName":"src-nixos"},"message":{"content":"done"}}"#;
        assert_eq!(parse_line(line).unwrap().from, "peer src-nixos");
    }

    #[test]
    fn follows_appended_lines_but_not_partial_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let first = r#"{"type":"user","origin":{"kind":"human"},"message":{"content":"one"}}"#;
        fs::write(&path, format!("{first}\n{{\"type\":\"assistant\"")).unwrap();
        let (messages, end) = read_from(&path, 0).unwrap();
        assert_eq!(messages.len(), 1);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        use std::io::Write;
        writeln!(
            f,
            r#","message":{{"content":[{{"type":"text","text":"two"}}]}}}}"#
        )
        .unwrap();
        let (messages, _) = read_from(&path, end).unwrap();
        assert_eq!(messages[0].text, "two");
    }
}
