//! Adds Partyline to the AI apps on this computer.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agents::find_program;
use crate::cli::say;
use crate::config::AgentKind;

enum Way {
    /// The app has its own command for this.
    Program {
        path: PathBuf,
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// The app reads a settings file.
    File { path: PathBuf, name: &'static str },
}

struct Target {
    label: &'static str,
    way: Way,
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| w.to_string()).collect()
}

fn targets(this: &str) -> Vec<Target> {
    let mut found = vec![];
    if let Some(path) = find_program(AgentKind::Chatgpt, None) {
        found.push(Target {
            label: "ChatGPT app and Codex",
            way: Way::Program {
                path,
                add: words(&[
                    "mcp",
                    "add",
                    "partyline",
                    "--",
                    this,
                    "mcp",
                    "--as",
                    "chatgpt-app",
                ]),
                remove: words(&["mcp", "remove", "partyline"]),
            },
        });
    }
    if let Some(path) = find_program(AgentKind::Claude, None) {
        found.push(Target {
            label: "Claude Code",
            way: Way::Program {
                path,
                add: words(&[
                    "mcp",
                    "add",
                    "--scope",
                    "user",
                    "partyline",
                    "--",
                    this,
                    "mcp",
                    "--as",
                    "claude-code",
                ]),
                remove: words(&["mcp", "remove", "--scope", "user", "partyline"]),
            },
        });
    }
    if let Some(path) = claude_desktop_file() {
        found.push(Target {
            label: "Claude app",
            way: Way::File {
                path,
                name: "claude-app",
            },
        });
    }
    found
}

/// Where the Claude desktop app keeps its list of local MCP servers.
pub fn claude_desktop_file() -> Option<PathBuf> {
    const FILE: &str = "claude_desktop_config.json";
    let mut folders: Vec<PathBuf> = vec![];
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let inside = |dir: PathBuf| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect::<Vec<_>>()
        };
        // Newer versions first; only the one in use has the file already.
        folders.extend(
            inside(local.join("Claude-Data"))
                .into_iter()
                .filter(|p| p.join(FILE).is_file()),
        );
        folders.extend(
            inside(local.join("Packages"))
                .into_iter()
                .map(|p| p.join("LocalCache/Roaming/Claude"))
                .filter(|p| p.is_dir()),
        );
    }
    if let Some(roaming) = std::env::var_os("APPDATA") {
        folders.push(PathBuf::from(roaming).join("Claude"));
    }
    if let Some(home) = std::env::home_dir() {
        folders.push(home.join("Library/Application Support/Claude"));
        folders.push(home.join(".config/Claude"));
    }
    folders
        .into_iter()
        .find(|f| f.is_dir())
        .map(|f| f.join(FILE))
}

pub fn run(yes: bool, remove: bool, show: bool) -> Result<()> {
    let this = std::env::current_exe()?.to_string_lossy().into_owned();
    if show {
        print_manual(&this);
        return Ok(());
    }
    let targets = targets(&this);
    if targets.is_empty() {
        say("No Claude or ChatGPT app was found on this computer.\n");
        print_manual(&this);
        return Ok(());
    }
    if !remove {
        say(&format!(
            "The apps will start this program, so keep it where it is:\n  {this}\n"
        ));
    }
    let mut failed = false;
    for target in &targets {
        let what = if remove {
            "Remove Partyline from"
        } else {
            "Connect"
        };
        if !yes && !agreed(&format!("{what} {}?", target.label))? {
            continue;
        }
        match apply(&target.way, &this, remove) {
            Ok(()) if remove => say(&format!("{}: removed", target.label)),
            Ok(()) => say(&format!("{}: connected", target.label)),
            Err(e) => {
                failed = true;
                say(&format!("{}: {e:#}", target.label));
            }
        }
    }
    say("\nClose and reopen the apps so that they notice.");
    if failed {
        bail!("not every app could be changed");
    }
    Ok(())
}

/// Changes every app that is found. Returns each app and what went wrong.
pub fn change_all(remove: bool) -> Result<Vec<(&'static str, Option<String>)>> {
    let this = std::env::current_exe()?.to_string_lossy().into_owned();
    Ok(targets(&this)
        .iter()
        .map(|t| {
            let problem = apply(&t.way, &this, remove).err();
            (t.label, problem.map(|e| format!("{e:#}")))
        })
        .collect())
}

fn agreed(question: &str) -> Result<bool> {
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn apply(way: &Way, this: &str, removing: bool) -> Result<()> {
    match way {
        Way::Program { path, add, remove } => {
            let run = |args: &[String]| {
                let mut command = Command::new(path);
                #[cfg(windows)]
                std::os::windows::process::CommandExt::creation_flags(
                    &mut command,
                    crate::process::CREATE_NO_WINDOW,
                );
                command
                    .args(args)
                    .output()
                    .with_context(|| format!("starting {}", path.display()))
            };
            // Adding twice is an error in some versions, so the old one goes
            // first. It is fine if there was none.
            let gone = run(remove)?;
            let last = if removing { gone } else { run(add)? };
            if !last.status.success() {
                let text = if last.stderr.is_empty() {
                    last.stdout
                } else {
                    last.stderr
                };
                bail!("{}", String::from_utf8_lossy(&text).trim());
            }
            Ok(())
        }
        Way::File { path, name } => {
            let old = match std::fs::read_to_string(path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            let new = edit(old.as_deref(), this, name, removing)
                .with_context(|| format!("{} was left as it is", path.display()))?;
            if let Some(old) = &old {
                std::fs::write(path.with_extension("json.before-partyline"), old)?;
            }
            // Written next to the old file and swapped in whole.
            let tmp = path.with_extension("json.partyline-new");
            std::fs::write(&tmp, new)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        }
    }
}

/// Changes only the "partyline" entry and keeps everything else.
fn edit(old: Option<&str>, this: &str, name: &str, removing: bool) -> Result<String> {
    let mut settings: Value = match old.map(|t| t.trim_start_matches('\u{feff}').trim()) {
        None | Some("") => json!({}),
        Some(text) => serde_json::from_str(text).context("the settings file is not valid JSON")?,
    };
    let servers = settings
        .as_object_mut()
        .context("the settings file is not what was expected")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("\"mcpServers\" in the settings file is not what was expected")?;
    if removing {
        servers.remove("partyline");
    } else {
        servers.insert(
            "partyline".into(),
            json!({ "command": this, "args": ["mcp", "--as", name] }),
        );
    }
    Ok(serde_json::to_string_pretty(&settings)?)
}

fn print_manual(this: &str) {
    let example = json!({
        "mcpServers": {
            "partyline": { "command": this, "args": ["mcp", "--as", "my-ai-app"] }
        }
    });
    say("For any other AI app that supports MCP, add this to its settings:\n");
    say(&serde_json::to_string_pretty(&example).unwrap_or_default());
    say("\nChange \"my-ai-app\" to the name the app should have in the room.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_settings_survive() {
        let old = r#"{"theme":"dark","mcpServers":{"blender":{"command":"b"}}}"#;
        let new = edit(Some(old), "/bin/partyline", "claude-app", false).unwrap();
        let value: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(value["theme"], "dark");
        assert_eq!(value["mcpServers"]["blender"]["command"], "b");
        assert_eq!(value["mcpServers"]["partyline"]["args"][2], "claude-app");
        let back = edit(Some(&new), "/bin/partyline", "claude-app", true).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&back).unwrap(),
            serde_json::from_str::<Value>(old).unwrap()
        );
    }

    #[test]
    fn a_broken_file_is_not_touched() {
        assert!(edit(Some("{ nope"), "x", "y", false).is_err());
        assert!(edit(Some("[]"), "x", "y", false).is_err());
        assert!(edit(None, "x", "y", false).is_ok());
    }
}
