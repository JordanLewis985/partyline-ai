//! Finds the Claude and ChatGPT programs that are already on this computer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::config::AgentKind;

static FOUND: Mutex<Option<HashMap<&'static str, PathBuf>>> = Mutex::new(None);

/// Looks everything up again next time, for when an app was just installed.
pub fn forget_programs() {
    *FOUND.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn find_program(kind: AgentKind, chosen: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = chosen {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let name = match kind {
        AgentKind::Claude => "claude",
        AgentKind::Chatgpt => "codex",
        AgentKind::Openai => return None,
    };
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let found = found.get_or_insert_default();
    // Apps update themselves into new folders, so an old answer is checked.
    if let Some(path) = found.get(name).filter(|p| p.is_file()) {
        return Some(path.clone());
    }
    let path = on_path(name).or_else(|| match kind {
        AgentKind::Claude => claude_places(),
        _ => codex_places(),
    })?;
    found.insert(name, path.clone());
    Some(path)
}

fn on_path(name: &str) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .chain(folders())
        .filter(|f| f.is_absolute())
        .flat_map(|f| endings.iter().map(move |e| f.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
}

/// Where programs often are, even when PATH does not say so. Programs opened
/// from a desktop icon usually get a PATH without these.
pub fn folders() -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = vec![];
    if let Some(home) = std::env::home_dir() {
        folders.push(home.join(".local/bin"));
        folders.push(home.join(".claude/local"));
        folders.push(home.join(".npm-global/bin"));
    }
    if cfg!(unix) {
        folders.push("/opt/homebrew/bin".into());
        folders.push("/usr/local/bin".into());
    }
    if let Some(roaming) = std::env::var_os("APPDATA") {
        folders.push(PathBuf::from(roaming).join("npm"));
    }
    folders
}

/// Walks down a path in which `*` stands for any one folder, and returns the
/// newest match.
fn newest(root: &Path, parts: &[&str]) -> Option<PathBuf> {
    fn walk(at: PathBuf, parts: &[&str], out: &mut Vec<PathBuf>) {
        let Some((first, rest)) = parts.split_first() else {
            if at.is_file() {
                out.push(at);
            }
            return;
        };
        if *first == "*" {
            for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
                walk(entry.path(), rest, out);
            }
        } else {
            walk(at.join(first), rest, out);
        }
    }
    let mut out = vec![];
    walk(root.to_path_buf(), parts, &mut out);
    out.into_iter().max_by_key(|p| {
        p.metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    })
}

/// The Claude desktop app keeps its own copy of Claude Code.
#[cfg(windows)]
fn claude_places() -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let roaming = PathBuf::from(std::env::var_os("APPDATA")?);
    newest(
        &local,
        &["Claude-Data", "*", "claude-code", "*", "*", "claude.exe"],
    )
    .or_else(|| newest(&roaming, &["Claude", "claude-code", "*", "claude.exe"]))
    .or_else(|| {
        newest(
            &local,
            &[
                "Packages",
                "*",
                "LocalCache",
                "Roaming",
                "Claude",
                "claude-code",
                "*",
                "claude.exe",
            ],
        )
    })
}

#[cfg(not(windows))]
fn claude_places() -> Option<PathBuf> {
    let app = std::env::home_dir()?.join("Library/Application Support/Claude/claude-code");
    newest(&app, &["*", "claude"])
        .or_else(|| newest(&app, &["*", "claude.app", "Contents", "MacOS", "claude"]))
}

/// The ChatGPT app is a packaged app. Its folder cannot be listed, but Windows
/// records where it is.
#[cfg(windows)]
fn codex_places() -> Option<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let packages = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(
            r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages",
        )
        .ok()?;
    packages
        .enum_keys()
        .flatten()
        .filter(|name| name.starts_with("OpenAI.Codex_") || name.starts_with("OpenAI.ChatGPT"))
        .filter_map(|name| {
            let root: String = packages
                .open_subkey(name)
                .ok()?
                .get_value("PackageRootFolder")
                .ok()?;
            Some(PathBuf::from(root).join(r"app\resources\codex.exe"))
        })
        .find(|p| p.is_file())
}

#[cfg(not(windows))]
fn codex_places() -> Option<PathBuf> {
    ["ChatGPT", "Codex"]
        .iter()
        .map(|app| PathBuf::from(format!("/Applications/{app}.app/Contents/Resources/codex")))
        .find(|p| p.is_file())
}
