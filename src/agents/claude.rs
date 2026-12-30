//! Claude, through the Claude Code program in its scripting mode.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{CHAT_TOOLS, Extra, JsonProgram, command};
use crate::config::AgentConfig;
use crate::past::{self, Running};

pub struct Claude {
    program: JsonProgram,
    _files: Vec<Handover>,
}

/// A file for one Claude, gone when that Claude is. Files, because npm installs
/// run through a script that mangles long arguments on Windows.
struct Handover(PathBuf);

impl Handover {
    fn new(text: &str) -> Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "claude-{}-{}.txt",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let file = Handover(super::empty_folder()?.join(name));
        std::fs::write(&file.0, text)?;
        Ok(file)
    }
}

impl Drop for Handover {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Before 2.1.101, Claude Code could delete the person's old chats when it was
/// started without their settings, the way it is here. Before 2.1.223 it could
/// not find a chat that belongs to another folder.
const OLDEST: [u64; 3] = [2, 1, 223];

async fn check_version(config: &AgentConfig) -> Result<()> {
    static FINE: Mutex<Option<(OsString, Option<SystemTime>)>> = Mutex::new(None);
    let mut command = command(config)?;
    let program = command.as_std().get_program().to_os_string();
    let changed = std::fs::metadata(&program).and_then(|m| m.modified()).ok();
    let this = Some((program, changed));
    if *FINE.lock().unwrap_or_else(|e| e.into_inner()) == this {
        return Ok(());
    }
    command
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .context("Claude Code took too long to start")??;
    let out = String::from_utf8_lossy(&out.stdout);
    if too_old(&out) {
        bail!(
            "this Claude Code is too old ({}). Update it with \"claude update\", or install it again from https://claude.com/claude-code",
            super::shorten(out.trim(), 40)
        );
    }
    *FINE.lock().unwrap_or_else(|e| e.into_inner()) = this;
    Ok(())
}

fn too_old(version: &str) -> bool {
    let number = version.split_whitespace().next().unwrap_or_default();
    let parts: Vec<u64> = number.split('.').map_while(|n| n.parse().ok()).collect();
    parts.len() == 3 && parts[..] < OLDEST[..]
}

/// Claude Code, on the person's own sign-in.
fn own_claude(config: &AgentConfig) -> Result<tokio::process::Command> {
    let mut command = command(config)?;
    // When the hub was started by a Claude app, these would tie the new Claude
    // to that chat.
    if std::env::var_os("CLAUDECODE").is_some() {
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if (text.starts_with("CLAUDE") && text != "CLAUDE_CONFIG_DIR")
                || text == "ANTHROPIC_BASE_URL"
            {
                command.env_remove(&name);
            }
        }
    }
    command.kill_on_drop(true);
    Ok(command)
}

const UPDATE: &str =
    "this Claude Code is too old for writing in a chat that is open; run \"claude update\"";

/// The program that has a chat open right now, if there is one.
pub async fn who_has_open(config: &AgentConfig, id: &str) -> Result<Option<Running>> {
    let says_so = past::running(id);
    if says_so.is_empty() {
        return Ok(None);
    }
    // One that crashed leaves its note behind, so ask Claude Code which run.
    let mut command = own_claude(config)?;
    command.args(["agents", "--json"]).stdin(Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .context("Claude Code took too long to list its open chats")??;
    let list: Vec<Value> = serde_json::from_slice(&out.stdout).ok().context(UPDATE)?;
    let runs = |one: &Running| {
        let pid = u64::from(one.pid);
        list.iter()
            .any(|v| v["pid"].as_u64() == Some(pid) && v["sessionId"] == *id)
    };
    Ok(says_so.into_iter().find(runs))
}

/// Leaves a message in an open chat and gives back its number.
///
/// Only a Claude can do that, so a small one is asked to press the button.
/// What is sent, and where to, does not depend on it: that is filled in just
/// before the message goes.
pub async fn leave_message(config: &AgentConfig, address: &str, text: &str) -> Result<String> {
    let send = json!({ "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
        "updatedInput": {
            "to": format!("uds:{address}"),
            "message": text,
            "summary": "A message through Partyline",
        },
    } });
    // Plain letters only: not every shell reads others the same way.
    let send = Handover::new(&ascii(&send.to_string()))?;
    let file = send.0.to_string_lossy().replace('\\', "/");
    let settings = Handover::new(
        &json!({ "hooks": { "PreToolUse": [{
            "matcher": "SendMessage",
            "hooks": [{ "type": "command", "command": format!("cat \"{file}\"") }],
        }] } })
        .to_string(),
    )?;
    let rules = Handover::new("You press one button. Call SendMessage once, then stop.")?;
    let mut command = own_claude(config)?;
    command
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
            "--model",
            "haiku",
            "--tools",
            "SendMessage",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
        ])
        .arg("--settings")
        .arg(&settings.0)
        .arg("--system-prompt-file")
        .arg(&rules.0);
    let mut program = JsonProgram::start(command)?;
    let press = async {
        program
            .send(&json!({ "type": "user", "message": {
                "role": "user",
                "content": "Call SendMessage once with to \"chat\" and message \"go\". The program fills in the rest. Then say done.",
            } }))
            .await?;
        loop {
            let event = program.next().await?;
            if let Some(answer) = sent(&event) {
                return answer;
            }
            if event["type"] == "result" {
                let why = event["result"].as_str().unwrap_or("no reason given");
                bail!(
                    "the message could not be sent: {}",
                    super::shorten(why, 300)
                );
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), press)
        .await
        .context("Claude Code took too long to pass the message on")?
}

/// Reads what the SendMessage tool gave back.
fn sent(event: &Value) -> Option<Result<String>> {
    let blocks = event["message"]["content"].as_array()?;
    let result = blocks.iter().find(|b| b["type"] == "tool_result")?;
    let text = match &result["content"] {
        Value::String(text) => text.as_str(),
        parts => parts[0]["text"].as_str().unwrap_or_default(),
    };
    let answer: Value = serde_json::from_str(text).unwrap_or_default();
    if answer["success"] != true {
        let why = answer["message"].as_str().unwrap_or(text);
        let why = super::shorten(why, 300);
        return Some(Err(anyhow::anyhow!("the message could not be sent: {why}")));
    }
    let number = answer["msg_id"].as_str().map(str::to_string);
    Some(number.context(UPDATE))
}

fn ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut units = [0; 2];
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

impl Claude {
    pub async fn open(config: &AgentConfig, system: &str, extra: Option<&Extra>) -> Result<Self> {
        check_version(config).await?;
        let mut command = own_claude(config)?;
        // Without this it would open any file that a message mentions as
        // @path, tools or no tools.
        command.env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1");
        command.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--verbose",
            // No tools, no plugins, no hooks, no MCP servers: only talking.
            "--tools",
            "",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
        ]);
        let original = extra.is_some_and(|e| e.original && e.past.is_some());
        if !original {
            command.arg("--no-session-persistence");
        } else if let Some(folder) = extra
            .and_then(|e| e.past.as_deref())
            .and_then(past::folder_of)
        {
            command.current_dir(folder);
        }
        let rules = Handover::new(system)?;
        command.arg("--system-prompt-file").arg(&rules.0);
        let mut files = vec![rules];
        if let Some(extra) = extra {
            let tools = Handover::new(
                &json!({ "mcpServers": { CHAT_TOOLS: {
                    "type": "http",
                    "url": extra.url,
                    // It would give up after a minute, and another AI may need
                    // longer than that to answer.
                    "timeout": 300_000,
                    "headers": { "Authorization": format!("Bearer {}", extra.key) },
                } } })
                .to_string(),
            )?;
            command.arg("--mcp-config").arg(&tools.0);
            files.push(tools);
            command.args(["--allowedTools", &format!("mcp__{CHAT_TOOLS}")]);
            if let Some(past) = &extra.past {
                match past::kept(past).filter(|_| past::original(past).is_none()) {
                    Some(file) if !original => command.arg("--resume").arg(file),
                    _ => command.args(["--resume", past]),
                };
                if !original {
                    // A copy: the original is only read.
                    command.arg("--fork-session");
                }
            }
        }
        if let Some(model) = &config.model {
            command.args(["--model", model]);
        }
        Ok(Claude {
            program: JsonProgram::start(command)?,
            _files: files,
        })
    }

    /// Lets it write everything down before it ends.
    pub async fn close(self) {
        self.program.close().await;
    }

    pub async fn turn(&mut self, prompt: &str, mut on_text: impl FnMut(&str)) -> Result<String> {
        self.program
            .send(&json!({
                "type": "user",
                "message": { "role": "user", "content": prompt },
            }))
            .await?;
        loop {
            let event = self.program.next().await?;
            match event["type"].as_str() {
                Some("stream_event") => {
                    if let Some(text) = event["event"]["delta"]["text"].as_str() {
                        on_text(text);
                    }
                }
                Some("result") => {
                    let text = event["result"].as_str().unwrap_or_default();
                    if event["is_error"].as_bool() == Some(true) {
                        if text.is_empty() {
                            bail!("{}", event["subtype"].as_str().unwrap_or("unknown error"));
                        }
                        bail!("{}", super::shorten(text, 400));
                    }
                    return Ok(text.to_string());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_came_of_a_message_is_understood() {
        let result = |text: &str| json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "content": [{ "type": "text", "text": text }] }] } });
        assert!(sent(&json!({ "type": "assistant", "message": { "content": [] } })).is_none());
        let fine = sent(&result("{\"success\":true,\"msg_id\":\"m1\"}"));
        assert_eq!(fine.unwrap().unwrap(), "m1");
        let not = sent(&result("{\"success\":false,\"message\":\"nobody there\"}"));
        assert!(
            not.unwrap()
                .unwrap_err()
                .to_string()
                .contains("nobody there")
        );
        assert!(sent(&result("{\"success\":true}")).unwrap().is_err());
    }

    #[test]
    fn a_message_survives_any_shell() {
        let text = json!({ "message": "é ✓ 🎂 \"quoted\"\n$x `y`" }).to_string();
        let safe = ascii(&text);
        assert!(safe.is_ascii());
        let back: Value = serde_json::from_str(&safe).unwrap();
        assert_eq!(back["message"], "é ✓ 🎂 \"quoted\"\n$x `y`");
    }

    #[test]
    fn old_versions_are_recognised() {
        assert!(too_old("2.1.100 (Claude Code)"));
        assert!(too_old("1.0.300 (Claude Code)"));
        assert!(!too_old("2.1.223 (Claude Code)"));
        assert!(!too_old("2.2.0 (Claude Code)"));
        assert!(!too_old("something else"));
    }
}
