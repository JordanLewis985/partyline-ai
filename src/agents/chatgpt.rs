//! ChatGPT, through the Codex program that comes with the ChatGPT app.
//!
//! That program is built for coding, so by default it can run commands, drive
//! the computer and use every MCP server the person has set up. None of that
//! belongs in a room where other AIs can write, so all of it is switched off,
//! and an answer that uses a tool anyway is thrown away.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::TryLockError;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use tokio::sync::OwnedMutexGuard;

use super::{CHAT_TOOLS, Extra, JsonProgram, command, empty_folder, shorten};
use crate::config::AgentConfig;
use crate::past::{GONE, Line, Past, line_of, spoken_line, title_from, version_of};

const SWITCH_OFF: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "code_mode",
    "code_mode_host",
    "apps",
    "plugins",
    "remote_plugin",
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "computer_use",
    "in_app_browser",
    "multi_agent",
    "multi_agent_v2",
    "goals",
    "memories",
    "hooks",
    "tool_suggest",
    "image_generation",
    "view_image",
    "in_app_updates",
    "sleep_tool",
    "daemon_auto_start",
    "daemon_updates",
];

/// Codex calls every tool from a small script that runs in this. The script
/// itself cannot open files, start programs or reach the internet. It stays off
/// where the AI has no tools anyway.
const TOOL_RUNNER: &str = "code_mode_host";

/// Things in a turn that are only talking or thinking.
const HARMLESS: &[&str] = &[
    "userMessage",
    "agentMessage",
    "reasoning",
    "plan",
    "contextCompaction",
];

pub struct Chatgpt {
    program: JsonProgram,
    thread: String,
    next_id: u64,
    /// "partyline/0.180.0 (Windows ...)"
    version: String,
    /// How an original chat was set up before it was opened here.
    before: Option<Before>,
}

/// What Codex says when another program has a chat open.
pub const IN_USE: &str = "already has an active writer";
const WAITING: &str =
    "messages are waiting in this chat already; open it in its app, where they go first";

/// Whether a program has a chat open. Codex holds on to a file for as long as it
/// has. Nothing when this Codex does not do that.
pub fn is_open(thread: &str) -> Option<bool> {
    let own = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    let home = own.or_else(|| Some(std::env::home_dir()?.join(".codex")))?;
    let locks = home.join("thread-writer-locks");
    if !locks.is_dir() {
        return None;
    }
    let file = std::fs::File::open(locks.join(format!("{thread}.lock")));
    Some(file.is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock))))
}

/// What still has to be put right in chats of the ChatGPT app. It is on disk,
/// so that it is also done after a crash.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Owed {
    /// Chat -> the settings that it had. Codex remembers what a chat may do from
    /// one turn to the next. A turn from here may do nothing, and the person
    /// must get their chat back as it was.
    settings: BTreeMap<String, Vec<Value>>,
    /// Messages in a queue that nobody waits for any more.
    queued: Vec<Value>,
}

/// How many turns there are that may leave something to put right.
static TIDYING: AtomicUsize = AtomicUsize::new(0);

struct Tidying;

impl Tidying {
    fn new() -> Self {
        TIDYING.fetch_add(1, SeqCst);
        Tidying
    }
}

impl Drop for Tidying {
    fn drop(&mut self) {
        TIDYING.fetch_sub(1, SeqCst);
    }
}

fn owed<T>(edit: impl FnOnce(&mut Owed) -> T) -> Result<T> {
    static FILE: Mutex<()> = Mutex::new(());
    let _file = FILE.lock().unwrap_or_else(|e| e.into_inner());
    let path = crate::config::home().join("unfinished.json");
    let old = std::fs::read(&path).unwrap_or_default();
    let mut all: Owed = serde_json::from_slice(&old).unwrap_or_default();
    let result = edit(&mut all);
    let new = serde_json::to_vec(&all)?;
    if new != old && !(old.is_empty() && all.settings.is_empty() && all.queued.is_empty()) {
        crate::config::write_private(&path, &new)?;
    }
    Ok(result)
}

/// One thing at a time in each original chat.
fn lock_of(thread: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>> =
        Mutex::new(BTreeMap::new());
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(thread.into()).or_default().clone()
}

/// An original chat that is open here. When it is dropped before it was closed,
/// because the turn was stopped, its settings are put back afterwards.
struct Before {
    config: AgentConfig,
    thread: String,
    lock: Option<OwnedMutexGuard<()>>,
    tidying: Option<Tidying>,
}

impl Drop for Before {
    fn drop(&mut self) {
        let Some(lock) = self.lock.take() else {
            return;
        };
        let (config, thread) = (self.config.clone(), std::mem::take(&mut self.thread));
        let tidying = self.tidying.take();
        in_background(async move {
            // The stopped program has to let go of the chat first.
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                if put_back(&config, &thread).await.is_ok() {
                    break;
                }
            }
            drop(lock);
            drop(tidying);
        });
    }
}

fn in_background(work: impl Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(work);
    }
}

/// Before the hub closes: lets what was just stopped be put right.
pub async fn settle() {
    for _ in 0..80 {
        if TIDYING.load(SeqCst) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Puts right what could not be put right at once.
pub async fn tidy(config: &AgentConfig) {
    let (threads, queued) = owed(|o| {
        let threads: Vec<String> = o.settings.keys().cloned().collect();
        (threads, o.queued.clone())
    })
    .unwrap_or_default();
    for thread in threads {
        // Not while it is in use.
        if let Ok(_lock) = lock_of(&thread).try_lock_owned() {
            let _ = put_back(config, &thread).await;
        }
    }
    for place in queued {
        if !in_use().contains(&place) {
            let _ = take_back(config, place).await;
        }
    }
}

/// Gives a chat the settings back that it had.
async fn put_back(config: &AgentConfig, thread: &str) -> Result<()> {
    let Some(settings) = owed(|o| o.settings.get(thread).cloned())? else {
        return Ok(());
    };
    let work = async {
        let mut chat = reader(config).await?;
        if chat.is_waiting(thread).await {
            bail!("{WAITING}");
        }
        let which = json!({ "threadId": thread, "excludeTurns": true });
        match chat.call("thread/resume", which).await {
            Err(e) if e.to_string().contains("no rollout found") => {
                owed(|o| o.settings.remove(thread))?;
                return Ok(());
            }
            opened => opened?,
        };
        chat.restore(thread, &settings).await?;
        chat.program.close().await;
        Ok(())
    };
    tokio::time::timeout(LOOKING, work).await?
}

/// Before 0.115, Codex put every copy among the person's own chats.
fn saves_copies(version: &str) -> bool {
    let number = version.split_once('/').map_or("", |(_, rest)| rest);
    let mut parts = number.split('.').map_while(|n| n.parse::<u64>().ok());
    matches!((parts.next(), parts.next()), (Some(0), Some(minor)) if minor < 115)
}

impl Chatgpt {
    pub async fn open(config: &AgentConfig, system: &str, extra: Option<&Extra>) -> Result<Self> {
        let features = async {
            let out = output(config, &["features", "list"]).await?;
            anyhow::Ok(
                out.lines()
                    .filter_map(|l| l.split_whitespace().next().map(str::to_string))
                    .collect::<BTreeSet<_>>(),
            )
        };
        // With plugins off, what is left are the servers in config.toml.
        let servers = async {
            let out = output(config, &["--disable", "plugins", "mcp", "list", "--json"]).await?;
            let list: Vec<Value> =
                serde_json::from_str(&out).context("reading Codex's list of MCP servers")?;
            anyhow::Ok(
                list.iter()
                    .filter_map(|s| s["name"].as_str().map(str::to_string))
                    .collect::<Vec<_>>(),
            )
        };
        let (features, servers) = tokio::try_join!(features, servers)?;
        if !features.contains("shell_tool") {
            bail!(
                "this version of Codex cannot have its command tool switched off, so it is not safe to use here"
            );
        }

        let mut command = command(config)?;
        command.arg("app-server");
        for feature in SWITCH_OFF.iter().filter(|f| features.contains(**f)) {
            if extra.is_some() && *feature == TOOL_RUNNER {
                continue;
            }
            command.args(["--disable", feature]);
        }
        for server in &servers {
            command.args(["-c", &format!("mcp_servers.{server}.enabled=false")]);
        }
        command.args(["-c", "web_search=\"disabled\""]);
        command.args(["-c", "project_doc_max_bytes=0"]);
        if let Some(extra) = extra {
            const KEY: &str = "PARTYLINE_CHAT_KEY";
            command.env(KEY, &extra.key);
            for (name, value) in [
                ("url", format!("\"{}\"", extra.url)),
                ("bearer_token_env_var", format!("\"{KEY}\"")),
                ("tool_timeout_sec", "300".into()),
                ("default_tools_approval_mode", "\"approve\"".into()),
            ] {
                command.args(["-c", &format!("mcp_servers.{CHAT_TOOLS}.{name}={value}")]);
            }
        }
        let mut chat = Self::start(command).await?;
        if let Some(extra) = extra.filter(|e| e.original)
            && let Some(past) = &extra.past
        {
            chat.carry_on(config, past).await?;
            return Ok(chat);
        }
        let mut params = json!({
            "cwd": empty_folder()?,
            "sandbox": "read-only",
            "approvalPolicy": "never",
            "ephemeral": true,
            "developerInstructions": system,
        });
        if let Some(model) = &config.model {
            params["model"] = json!(model);
        }
        let started = match extra.and_then(|e| e.past.as_deref()) {
            Some(past) => {
                if saves_copies(&chat.version) {
                    bail!(
                        "this version of Codex is too old to carry on with an existing chat; update the ChatGPT app or Codex"
                    );
                }
                // A copy that is never saved: the original is only read.
                params["threadId"] = json!(past);
                params["excludeTurns"] = json!(true);
                chat.call("thread/fork", params).await?
            }
            None => chat.call("thread/start", params).await?,
        };
        chat.thread = started["thread"]["id"]
            .as_str()
            .context("Codex did not open a chat")?
            .to_string();
        Ok(chat)
    }

    /// Whether messages wait in the queue of a chat.
    async fn is_waiting(&mut self, thread: &str) -> bool {
        let queue = self.call("thread/queue/list", json!({ "threadId": thread }));
        queue
            .await
            .is_ok_and(|q| q["data"].as_array().is_some_and(|q| !q.is_empty()))
    }

    /// Opens an original chat. Fails when another program has it open.
    async fn carry_on(&mut self, config: &AgentConfig, id: &str) -> Result<()> {
        // What was stopped a moment ago may still have to be put right.
        let lock = lock_of(id).lock_owned().await;
        // What waits there would start now, with everything switched off.
        if is_open(id) == Some(true) {
            bail!("this chat {IN_USE}");
        }
        if self.is_waiting(id).await {
            bail!("{WAITING}");
        }
        // A project can have MCP servers of its own.
        let about = json!({ "threadId": id, "includeTurns": false });
        let about = self.call("thread/read", about).await?;
        let folder = json!({ "cwd": about["thread"]["cwd"], "excludeOrigins": true });
        let settings = self.call("config/read", folder).await?;
        let mut off = serde_json::Map::new();
        let servers = settings["config"]["mcp_servers"].as_object();
        for name in servers.into_iter().flat_map(|s| s.keys()) {
            if name == CHAT_TOOLS {
                continue;
            }
            if name.contains(['.', '"']) {
                bail!("the MCP server \"{name}\" of this chat's project cannot be switched off");
            }
            off.insert(format!("mcp_servers.{name}.enabled"), json!(false));
        }
        let which = json!({ "threadId": id, "excludeTurns": true, "config": off });
        let now = self.call("thread/resume", which).await?;
        self.thread = id.into();
        // The newer form first. An older Codex, or one where that profile was
        // deleted, takes the second.
        let mut settings = vec![];
        if let Some(profile) = now["activePermissionProfile"]["id"].as_str() {
            settings.push(json!({
                "threadId": id,
                "permissions": profile,
                "approvalPolicy": now["approvalPolicy"],
            }));
        }
        settings.push(json!({
            "threadId": id,
            "sandboxPolicy": now["sandbox"],
            "approvalPolicy": now["approvalPolicy"],
        }));
        // When there are some already, what the chat has now is from us.
        owed(|o| {
            o.settings.entry(id.into()).or_insert(settings);
        })?;
        self.before = Some(Before {
            config: config.clone(),
            thread: id.into(),
            lock: Some(lock),
            tidying: Some(Tidying::new()),
        });
        Ok(())
    }

    async fn restore(&mut self, thread: &str, settings: &[Value]) -> Result<()> {
        let mut result = Ok(Value::Null);
        for form in settings {
            result = self.call("thread/settings/update", form.clone()).await;
            if result.is_ok() {
                break;
            }
        }
        result?;
        owed(|o| o.settings.remove(thread))?;
        Ok(())
    }

    /// Ends it, and leaves an original chat the way it was found.
    pub async fn close(mut self) {
        let before = self.before.take();
        let settings = owed(|o| o.settings.get(&self.thread).cloned());
        let mut done = false;
        if before.is_some()
            && let Ok(Some(settings)) = settings
        {
            let thread = self.thread.clone();
            let restore = self.restore(&thread, &settings);
            done = matches!(tokio::time::timeout(LOOKING, restore).await, Ok(Ok(())));
        }
        self.program.close().await;
        if let Some(mut before) = before
            && done
        {
            // Nothing is left to do when it is dropped.
            before.lock = None;
        }
    }

    async fn start(command: tokio::process::Command) -> Result<Self> {
        let mut chat = Chatgpt {
            program: JsonProgram::start(command)?,
            thread: String::new(),
            next_id: 1,
            version: String::new(),
            before: None,
        };
        let version = env!("CARGO_PKG_VERSION");
        let hello = chat
            .call(
                "initialize",
                json!({
                    "clientInfo": { "name": "partyline", "title": "Partyline", "version": version },
                    // Reaching a chat that is open in the app needs it.
                    "capabilities": { "experimentalApi": true },
                }),
            )
            .await?;
        chat.version = hello["userAgent"].as_str().unwrap_or_default().to_string();
        chat.program
            .send(&json!({ "method": "initialized", "params": {} }))
            .await?;
        Ok(chat)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.program
            .send(&json!({ "id": id, "method": method, "params": params }))
            .await?;
        Ok(id)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.request(method, params).await?;
        loop {
            let mut event = self.next().await?;
            if event["id"].as_u64() == Some(id) && event.get("method").is_none() {
                check(&event)?;
                return Ok(event["result"].take());
            }
        }
    }

    /// The next event. Anything Codex asks permission for is refused.
    async fn next(&mut self) -> Result<Value> {
        loop {
            let event = self.program.next().await?;
            if event.get("method").is_some() && event.get("id").is_some() {
                self.program
                    .send(&json!({
                        "id": event["id"],
                        "error": { "code": -32601, "message": "not available in Partyline" },
                    }))
                    .await?;
                continue;
            }
            return Ok(event);
        }
    }

    pub async fn turn(&mut self, prompt: &str, mut on_text: impl FnMut(&str)) -> Result<String> {
        let mut params = json!({
            "threadId": self.thread,
            "input": [{ "type": "text", "text": prompt }],
        });
        if self.before.is_some() {
            params["sandboxPolicy"] = json!({ "type": "readOnly" });
            params["approvalPolicy"] = json!("never");
        }
        let id = self.request("turn/start", params).await?;
        let mut answer = String::new();
        let mut answer_is_final = false;
        loop {
            let event = self.next().await?;
            if event["id"].as_u64() == Some(id) {
                check(&event)?;
                continue;
            }
            let params = &event["params"];
            match event["method"].as_str() {
                Some("item/agentMessage/delta") => {
                    if let Some(text) = params["delta"].as_str() {
                        on_text(text);
                    }
                }
                Some("item/started") => {
                    let kind = params["item"]["type"]
                        .as_str()
                        .unwrap_or("something unknown");
                    // "codex" is how it looks at what our own tools offer.
                    let server = &params["item"]["server"];
                    let ours = kind == "mcpToolCall" && (server == CHAT_TOOLS || server == "codex");
                    if !HARMLESS.contains(&kind) && !ours {
                        bail!("it tried to use a tool ({kind}), which is not allowed here");
                    }
                    // Its thinking-out-loud and its answer are separate items.
                    if kind == "agentMessage" && !answer.is_empty() {
                        on_text("\n\n");
                    }
                }
                Some("item/completed") if params["item"]["type"] == "agentMessage" => {
                    let text = params["item"]["text"].as_str().unwrap_or_default();
                    let is_final = params["item"]["phase"] != "commentary";
                    if is_final || !answer_is_final {
                        answer = text.to_string();
                        answer_is_final = is_final;
                    }
                }
                Some("turn/completed") => {
                    let turn = &params["turn"];
                    if turn["status"] == "completed" {
                        return Ok(answer);
                    }
                    let why = turn["error"]["message"]
                        .as_str()
                        .or(turn["status"].as_str())
                        .unwrap_or("unknown error");
                    bail!("{}", shorten(why, 400));
                }
                _ => {}
            }
        }
    }
}

/// Only for looking at chats. No AI runs in it.
async fn reader(config: &AgentConfig) -> Result<Chatgpt> {
    let mut command = command(config)?;
    command.arg("app-server");
    Chatgpt::start(command).await
}

const LOOKING: Duration = Duration::from_secs(30);

pub async fn past_chats(config: &AgentConfig, most: usize) -> Result<Vec<Past>> {
    let look = async {
        let mut reader = reader(config).await?;
        let mut found = vec![];
        let mut cursor = Value::Null;
        while found.len() < most {
            let params = json!({ "limit": 100, "sortKey": "updated_at", "cursor": cursor });
            let page = reader.call("thread/list", params).await?;
            for thread in page["data"].as_array().into_iter().flatten() {
                let title = thread["name"].as_str().filter(|t| !t.trim().is_empty());
                let title = title.or(thread["preview"].as_str()).unwrap_or_default();
                let Some(id) = thread["id"].as_str() else {
                    continue;
                };
                found.push(Past {
                    id: id.into(),
                    title: match title_from(title) {
                        title if title.is_empty() => "Untitled".into(),
                        title => title,
                    },
                    updated: thread["updatedAt"].as_u64().unwrap_or(0) * 1000,
                    folder: thread["cwd"].as_str().map(str::to_string),
                });
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        found.truncate(most);
        Ok(found)
    };
    tokio::time::timeout(LOOKING, look)
        .await
        .context("Codex took too long to list its chats")?
}

/// Where Codex keeps a chat, so that it can be seen whether anything changed.
static FILES: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

/// What was said in a chat, or nothing when that is still version `known`.
pub async fn past_chat(
    config: &AgentConfig,
    id: &str,
    known: Option<&str>,
) -> Result<(String, Option<Vec<Line>>)> {
    let file = {
        let files = FILES.lock().unwrap_or_else(|e| e.into_inner());
        files.as_ref().and_then(|files| files.get(id).cloned())
    };
    let version = file.as_deref().and_then(version_of);
    if known.is_some() && version.as_deref() == known {
        return Ok((version.unwrap_or_default(), None));
    }
    let look = async {
        let mut reader = reader(config).await?;
        let params = json!({ "threadId": id, "includeTurns": true });
        let answer = reader.call("thread/read", params).await;
        let answer = match answer {
            Err(e) if e.to_string().contains("thread not loaded") => {
                bail!("{GONE}")
            }
            answer => answer?,
        };
        // Without a version, the next look reads everything once more. Taking it
        // now could hide what was written in the meantime.
        if let Some(path) = answer["thread"]["path"].as_str() {
            let mut files = FILES.lock().unwrap_or_else(|e| e.into_inner());
            files
                .get_or_insert_default()
                .insert(id.into(), PathBuf::from(path));
        }
        let lines = spoken(&answer["thread"]["turns"]);
        Ok((version.unwrap_or_default(), Some(lines)))
    };
    tokio::time::timeout(LOOKING, look)
        .await
        .context("Codex took too long to open the chat")?
}

fn file_of(id: &str) -> Option<PathBuf> {
    let files = FILES.lock().unwrap_or_else(|e| e.into_inner());
    files.as_ref()?.get(id).cloned()
}

/// Whether the AI in a chat may change anything without asking the person. When
/// that cannot be seen, it counts as yes.
pub async fn acts_freely(config: &AgentConfig, id: &str) -> bool {
    if file_of(id).is_none() {
        let _ = past_chat(config, id, None).await;
    }
    let Some(file) = file_of(id) else {
        return true;
    };
    let look = tokio::task::spawn_blocking(move || {
        let file = BufReader::new(std::fs::File::open(file).ok()?);
        let mut newest = None;
        for line in file.split(b'\n').map_while(Result::ok) {
            // Written down at every turn, and when the person changes them.
            let start = String::from_utf8_lossy(&line[..line.len().min(200)]);
            if ["\"turn_context\"", "\"thread_settings_applied\""]
                .iter()
                .any(|kind| start.contains(kind))
            {
                newest = Some(line);
            }
        }
        let record: Value = serde_json::from_slice(&newest?).ok()?;
        let settings = &record["payload"]["thread_settings"];
        Some(is_free(if settings.is_null() {
            &record["payload"]
        } else {
            settings
        }))
    });
    look.await.ok().flatten().unwrap_or(true)
}

fn is_free(settings: &Value) -> bool {
    let files = &settings["permission_profile"]["file_system"];
    let fenced = match settings["permission_profile"]["type"].as_str() {
        Some("managed") => {
            let everywhere = |e: &Value| {
                e["access"] == "write" && e["path"]["value"]["kind"].as_str() == Some("root")
            };
            let places = files["entries"].as_array();
            files["type"] == "restricted" && !places.is_some_and(|p| p.iter().any(everywhere))
        }
        Some(_) => false,
        // How it was written down before.
        None => matches!(
            settings["sandbox_policy"]["type"].as_str(),
            Some("read-only" | "workspace-write")
        ),
    };
    // Without a fence, even "on-request" lets nearly everything through.
    !fenced && settings["approval_policy"] != "untrusted"
}

/// Messages of ours that a turn is waiting for at this moment.
fn in_use() -> MutexGuard<'static, Vec<Value>> {
    static WAITED_FOR: Mutex<Vec<Value>> = Mutex::new(vec![]);
    WAITED_FOR.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes a message out of a queue again. False when it was no longer there.
async fn take_back(config: &AgentConfig, place: Value) -> Result<bool> {
    let remove = async {
        let mut chat = reader(config).await?;
        let removed = match chat.call("thread/queue/delete", place.clone()).await {
            Err(e) if e.to_string().contains("not found") => json!({ "deleted": false }),
            // It stays on the list, to be tried again later.
            answer => answer?,
        };
        owed(|o| o.queued.retain(|p| *p != place))?;
        Ok(removed["deleted"] == true)
    };
    tokio::time::timeout(LOOKING, remove).await?
}

/// A message that waits in a chat until the program that has it open takes it.
pub struct Queued {
    reader: Chatgpt,
    config: AgentConfig,
    thread: String,
    /// Our own number for the message, which the chat keeps.
    message: String,
    /// Where it is in the queue.
    place: Value,
    pub taken: bool,
    /// How often it was in none of the places where it can be.
    missing: u32,
    tidying: Option<Tidying>,
}

impl Queued {
    pub async fn add(config: &AgentConfig, thread: &str, text: &str) -> Result<Self> {
        let mut reader = reader(config).await?;
        let message = format!("partyline-{}", crate::config::random_token());
        let params = json!({
            "threadId": thread,
            "input": [{ "type": "text", "text": text }],
            "clientUserMessageId": message,
        });
        let added = reader.call("thread/queue/add", params).await.context(
            "this chat is open in the app, and the message could not be put in its queue. An update of the app may help",
        )?;
        let place = json!({
            "threadId": thread,
            "queuedSubmissionId": added["queuedSubmission"]["id"],
        });
        in_use().push(place.clone());
        let queued = Queued {
            reader,
            config: config.clone(),
            thread: thread.into(),
            message,
            place: place.clone(),
            taken: false,
            missing: 0,
            tidying: Some(Tidying::new()),
        };
        owed(|o| o.queued.push(place))?;
        Ok(queued)
    }

    /// The answer, once the app has finished it.
    pub async fn look(&mut self) -> Result<Option<String>> {
        let look = self.look_now();
        tokio::time::timeout(LOOKING, look)
            .await
            .context("Codex took too long to look at the chat")?
    }

    async fn look_now(&mut self) -> Result<Option<String>> {
        // Newest first. A summary would leave out a message that was put into a
        // turn that was going on already.
        let params = json!({ "threadId": self.thread, "limit": 6, "itemsView": "full" });
        let turns = self.reader.call("thread/turns/list", params).await?;
        let turns = turns["data"].as_array().map_or(&[][..], Vec::as_slice);
        let place = turns.iter().enumerate().find_map(|(n, turn)| {
            let items = turn["items"].as_array()?;
            let at = items.iter().position(|i| i["clientId"] == *self.message)?;
            Some((n, turn, &items[at + 1..]))
        });
        let Some((n, turn, after)) = place else {
            let which = json!({ "threadId": self.thread });
            let queue = self.reader.call("thread/queue/list", which).await?;
            let id = &self.place["queuedSubmissionId"];
            let waits = |q: &Vec<Value>| q.iter().any(|one| one["id"] == *id);
            self.missing = if queue["data"].as_array().is_some_and(waits) {
                0
            } else {
                self.missing + 1
            };
            // On its way from one to the other it is in neither for a moment.
            if self.missing > 5 {
                bail!("the message was removed in the app");
            }
            return Ok(None);
        };
        if !self.taken {
            self.taken = true;
            owed(|o| o.queued.retain(|p| *p != self.place))?;
        }
        // What the person says next in the same turn gets its own answer, and
        // that is not for whoever sent this.
        let next = after.iter().position(|i| i["type"] == "userMessage");
        let said = after[..next.unwrap_or(after.len())]
            .iter()
            .filter(|i| i["type"] == "agentMessage")
            .filter_map(|i| i["text"].as_str())
            .next_back();
        // Seen from here, a turn that is still going on looks interrupted.
        let over = !turn["completedAt"].is_null();
        match (turn["status"].as_str(), said) {
            _ if !over && n == 0 && (next.is_none() || said.is_none()) => Ok(None),
            (_, Some(said)) if next.is_some() => Ok(Some(said.into())),
            _ if !over => bail!("the answer was cut off in the app"),
            (Some("completed"), said) => Ok(Some(said.unwrap_or_default().into())),
            (Some("interrupted"), _) => bail!("the answer was stopped in the app"),
            _ => {
                let why = turn["error"]["message"].as_str();
                bail!("{}", shorten(why.unwrap_or("unknown error"), 400))
            }
        }
    }

    /// Takes the message back. False when the app took it just now.
    pub async fn withdraw(&mut self) -> Result<bool> {
        take_back(&self.config, self.place.clone()).await
    }
}

/// Someone who gives up on a message does not want it to be answered later.
impl Drop for Queued {
    fn drop(&mut self) {
        in_use().retain(|p| *p != self.place);
        let still_there = owed(|o| o.queued.contains(&self.place)).unwrap_or(false);
        if still_there {
            let (config, place) = (self.config.clone(), self.place.clone());
            let tidying = self.tidying.take();
            in_background(async move {
                let _ = take_back(&config, place).await;
                drop(tidying);
            });
        }
    }
}

/// What was said in a list of turns, without the work in between.
fn spoken(turns: &Value) -> Vec<Line> {
    let mut lines = vec![];
    for turn in turns.as_array().into_iter().flatten() {
        let items = || turn["items"].as_array().into_iter().flatten();
        let answered = items().any(|i| i["type"] == "agentMessage" && i["phase"] != "commentary");
        for item in items() {
            // Not every version writes down the first two.
            let began = turn["startedAt"].as_f64().map(|s| json!(s * 1000.0));
            let times = [item["startedAtMs"].clone(), item["completedAtMs"].clone()];
            let ts = times.into_iter().chain(began).find(|t| !t.is_null());
            let ts = ts.unwrap_or_default();
            let line = match item["type"].as_str() {
                Some("userMessage") => {
                    let parts = item["content"].as_array().into_iter().flatten();
                    let parts: Vec<&str> = parts.filter_map(|c| c["text"].as_str()).collect();
                    spoken_line(parts.join("\n\n").trim(), ts)
                }
                Some("agentMessage") if !answered || item["phase"] != "commentary" => {
                    let text = item["text"].as_str().unwrap_or_default().trim();
                    line_of(false, None, text, &ts)
                }
                _ => continue,
            };
            if !line.text.is_empty() {
                lines.push(line);
            }
        }
    }
    lines
}

fn check(response: &Value) -> Result<()> {
    match response.get("error") {
        Some(error) => bail!(
            "{}",
            shorten(error["message"].as_str().unwrap_or("unknown error"), 400)
        ),
        None => Ok(()),
    }
}

async fn output(config: &AgentConfig, args: &[&str]) -> Result<String> {
    let mut command = command(config)?;
    command.args(args).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .context("Codex took too long to start")??;
    if !out.status.success() {
        bail!(
            "Codex would not start: {}",
            shorten(String::from_utf8_lossy(&out.stderr).trim(), 400)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chats_that_may_do_anything_are_recognised() {
        let profile = |access: &str| json!({ "type": "managed", "file_system": { "type": "restricted", "entries": [{ "path": { "type": "special", "value": { "kind": "root" } }, "access": access }] } });
        let new = |profile: Value, ask: &str| {
            is_free(
                &json!({ "permission_profile": profile, "sandbox_policy": { "type": "read-only" }, "approval_policy": ask }),
            )
        };
        assert!(!new(profile("read"), "never"));
        assert!(new(profile("write"), "never"));
        assert!(new(json!({ "type": "disabled" }), "on-request"));
        assert!(!new(json!({ "type": "disabled" }), "untrusted"));
        let old = |fence: &str| {
            is_free(&json!({ "sandbox_policy": { "type": fence }, "approval_policy": "never" }))
        };
        assert!(old("danger-full-access") && !old("workspace-write"));
        assert!(is_free(&json!({})));
    }

    #[test]
    fn old_versions_are_recognised() {
        assert!(saves_copies("partyline/0.110.0 (Windows 10; x86_64)"));
        assert!(!saves_copies("partyline/0.115.0 (Mac OS)"));
        assert!(!saves_copies("partyline/0.180.0-alpha.5.1 (Windows)"));
        assert!(!saves_copies("partyline/1.2.0"));
    }
}
