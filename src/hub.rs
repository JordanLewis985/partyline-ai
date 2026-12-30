//! The room itself: messages, who is around, and who should answer next.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::agents::Agents;
use crate::config::{self, Config};
use crate::past::title_from;
use crate::pipeline::{Mark, Run, RunState};

pub const MAIN_ROOM: &str = "main";
/// Starts the key of a chat with one AI. A room cannot have it in its name.
const CHAT_MARK: &str = "chat:";
const MAX_CHATS: usize = 500;
const MAX_TEXT: usize = 200_000;
const MAX_ROOMS: usize = 200;
const MAX_CURSORS: usize = 300;
/// How many answers connected apps may ask the hub's own AIs for, so that two
/// apps talking to each other can never burn through a subscription.
const ASK_LIMIT: usize = 30;
/// The same for everything that comes from a computer that joined with an
/// invite, and how much it may write.
const GUEST_ASK_LIMIT: usize = 60;
const GUEST_POST_LIMIT: usize = 300;
const LIMIT_WINDOW: Duration = Duration::from_secs(600);
/// Added to the name of a person on another computer. A name that someone picks
/// cannot contain brackets.
pub const GUEST_MARK: &str = " (guest)";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Human,
    Ai,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    /// Typed into the Partyline window.
    Window,
    /// Written by an AI that the hub runs itself.
    Hub,
    /// Sent by an AI app connected over MCP.
    Mcp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id: u64,
    pub room: String,
    pub from: String,
    pub kind: Kind,
    pub via: Via,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    /// Milliseconds since 1970.
    pub ts: u64,
    /// Which run of a connected app wrote it. Two chats in one app share a
    /// name, and this is how each can still read what the other wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The step of a pipeline that this message gives out, or answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<Mark>,
    /// The other chat that this message came from, or went to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
}

/// A chat between the person and one AI. Only the person sees it: it is not
/// open to the other AIs or to other computers, but another chat can send it a
/// message. Its messages are kept like those of a room, under its id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub agent: String,
    pub title: String,
    /// The chat in the AI's own app that this one carries on from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub past: Option<String>,
    /// Whether this one is that chat, so that what is written here is written
    /// there. Up to version 0.3 it was a copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub original: bool,
    pub updated: u64,
}

pub fn is_chat(room: &str) -> bool {
    room.starts_with(CHAT_MARK)
}

/// A connected app: the name everyone sees, and which run of it this is.
#[derive(Clone, Debug)]
pub struct Reader {
    pub name: String,
    pub session: Option<String>,
}

impl Reader {
    fn key(&self) -> String {
        match &self.session {
            Some(session) => format!("{}#{session}", self.name),
            None => self.name.clone(),
        }
    }

    fn wrote(&self, m: &Message) -> bool {
        m.via == Via::Mcp && m.from == self.name && m.session == self.session
    }
}

pub struct NewMessage {
    pub room: String,
    pub from: String,
    pub kind: Kind,
    pub via: Via,
    pub text: String,
    pub session: Option<String>,
    pub to: Vec<String>,
    pub reply_to: Option<u64>,
    /// When above zero, the hub's AIs take turns this many times.
    pub discuss: u32,
    /// The saved pipeline that this message is to go through.
    pub pipeline: Option<String>,
    /// The chat that sends this to another chat.
    pub chat: Option<String>,
    /// Came from a computer that joined with an invite.
    pub guest: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Message {
        message: Message,
    },
    /// A piece of an answer that is still being written.
    Delta {
        room: String,
        agent: String,
        text: String,
    },
    Status {
        room: String,
        agent: String,
        busy: bool,
        /// The newest message this is about.
        upto: u64,
    },
    /// A pipeline in a room moved on, or ended when there is no run.
    Run {
        room: String,
        run: Option<Run>,
    },
    /// Everything in a room was erased.
    Cleared {
        room: String,
    },
    /// Rooms, people or settings changed: ask for `/api/state` again.
    Changed,
}

impl Event {
    pub fn room(&self) -> Option<&str> {
        match self {
            Event::Message { message } => Some(&message.room),
            Event::Delta { room, .. }
            | Event::Status { room, .. }
            | Event::Run { room, .. }
            | Event::Cleared { room } => Some(room),
            Event::Changed => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Participant {
    pub name: String,
    /// Seconds since this app last did something.
    pub seen: u64,
}

struct Discussion {
    order: Vec<String>,
    left: u32,
    /// Whose turn it is, and the message that gave it to them.
    speaker: String,
    after: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    rooms: BTreeSet<String>,
    /// app name -> room -> last message it has read.
    cursors: BTreeMap<String, BTreeMap<String, u64>>,
    /// room -> the pipeline that is going through it. Kept on disk, because
    /// one that waits for the person may wait for days.
    #[serde(default)]
    runs: BTreeMap<String, Run>,
    #[serde(default)]
    chats: BTreeMap<String, Chat>,
}

struct Inner {
    messages: BTreeMap<String, Vec<Message>>,
    saved: Saved,
    log: File,
    next_id: u64,
    budget: HashMap<String, u32>,
    discussions: HashMap<String, Discussion>,
    /// room -> messages before this one are no longer to be answered.
    stopped: HashMap<String, u64>,
    /// Which chat is waiting for an answer from which other chat.
    waits: Vec<(String, String)>,
    apps: BTreeMap<String, Instant>,
    asks: Recent,
    guest_asks: Recent,
    guest_posts: Recent,
    busy: BTreeSet<(String, String)>,
}

/// When something was done lately, to keep it within a limit.
#[derive(Default)]
struct Recent(VecDeque<Instant>);

impl Recent {
    fn add(&mut self, count: usize, limit: usize) -> Result<()> {
        while self.0.front().is_some_and(|t| t.elapsed() > LIMIT_WINDOW) {
            self.0.pop_front();
        }
        if self.0.len() + count > limit {
            bail!("that is more than {limit} in 10 minutes; wait a little before going on");
        }
        self.0.extend(std::iter::repeat_n(Instant::now(), count));
        Ok(())
    }
}

pub struct Hub {
    pub config: RwLock<Config>,
    pub events: broadcast::Sender<Event>,
    pub agents: Agents,
    /// Lets the AI in a chat use the tools for that chat, and nothing else.
    chat_keys: Mutex<HashMap<String, String>>,
    inner: Mutex<Inner>,
    last_activity: AtomicU64,
}

/// Held while a chat waits for another one.
pub struct Waiting<'a>(&'a Hub, (String, String));

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        if let Some(at) = inner.waits.iter().position(|w| *w == self.1) {
            inner.waits.swap_remove(at);
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn log_path() -> PathBuf {
    config::home().join("messages.jsonl")
}

fn state_path() -> PathBuf {
    config::home().join("state.json")
}

/// Room names are used in file content, web addresses and prompts, so they
/// are kept simple.
pub fn clean_room(name: &str) -> Result<String> {
    let name = name.trim().trim_start_matches('#').to_lowercase();
    let name: String = name
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect();
    if name.is_empty() || name.chars().count() > 40 {
        bail!("a room name needs 1 to 40 characters");
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        bail!("a room name can only have letters, numbers, - and _");
    }
    Ok(name)
}

pub fn clean_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 32 {
        bail!("a name needs 1 to 32 characters");
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
    {
        bail!("a name can only have letters, numbers, spaces, - _ and .");
    }
    Ok(name.to_string())
}

/// Finds `@name` mentions of known names. `@claude-app` does not count as a
/// mention of `claude`, and neither does an address like `me@claude`.
pub fn mentions<'a>(text: &str, names: impl Iterator<Item = &'a String>) -> Vec<String> {
    let lower = text.to_lowercase();
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    names
        .filter(|name| {
            let needle = format!("@{}", name.to_lowercase());
            lower.match_indices(&needle).any(|(at, _)| {
                let before = lower[..at].chars().next_back();
                let after = lower[at + needle.len()..].chars().next();
                !before.is_some_and(is_word) && !after.is_some_and(is_word)
            })
        })
        .cloned()
        .collect()
}

impl Hub {
    pub fn open(config: Config) -> Result<Arc<Self>> {
        config::ensure_home()?;
        let mut messages: BTreeMap<String, Vec<Message>> = BTreeMap::new();
        let mut next_id = 1;
        let mut ends_clean = true;
        if let Ok(file) = File::open(log_path()) {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                ends_clean = line.ends_with(b"\n");
                // A line cut short by a crash is skipped, not fatal.
                if let Ok(message) = serde_json::from_slice::<Message>(&line) {
                    next_id = next_id.max(message.id + 1);
                    messages
                        .entry(message.room.clone())
                        .or_default()
                        .push(message);
                }
            }
        }
        let mut saved: Saved = std::fs::read(state_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        saved.rooms.insert(MAIN_ROOM.into());
        messages.retain(|room, _| !is_chat(room) || saved.chats.contains_key(room));
        for chat in saved.chats.values_mut() {
            if let Some(last) = messages.get(&chat.id).and_then(|m| m.last()) {
                chat.updated = last.ts;
            }
        }
        let rooms = messages.keys().filter(|room| !is_chat(room));
        saved.rooms.extend(rooms.cloned());
        let Saved { rooms, runs, .. } = &mut saved;
        runs.retain(|room, run| rooms.contains(room) && run.is_sound());
        for run in runs.values_mut() {
            // Nobody is working on it after a restart.
            if run.state == RunState::Working {
                run.state = RunState::Failed;
            }
        }
        let mut log = open_log()?;
        if !ends_clean {
            log.write_all(b"\n")?;
        }
        let (events, _) = broadcast::channel(4096);
        Ok(Arc::new(Hub {
            config: RwLock::new(config),
            events,
            agents: Agents::default(),
            chat_keys: Default::default(),
            inner: Mutex::new(Inner {
                messages,
                saved,
                log,
                next_id,
                budget: HashMap::new(),
                discussions: HashMap::new(),
                stopped: HashMap::new(),
                waits: vec![],
                apps: BTreeMap::new(),
                asks: Recent::default(),
                guest_asks: Recent::default(),
                guest_posts: Recent::default(),
                busy: BTreeSet::new(),
            }),
            last_activity: AtomicU64::new(now_ms()),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Changes settings, saves them, and only then makes them live.
    pub fn update_config(&self, change: impl FnOnce(&mut Config) -> Result<()>) -> Result<Config> {
        let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        change(&mut next)?;
        next.save()?;
        *guard = next.clone();
        drop(guard);
        self.emit(Event::Changed);
        Ok(next)
    }

    pub fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    pub fn touch(&self) {
        self.last_activity.store(now_ms(), Ordering::Relaxed);
    }

    /// How long nobody has used the hub. Zero while a window is open or an AI
    /// is writing.
    pub fn idle_for(&self) -> Duration {
        if self.events.receiver_count() > 0 || !self.lock().busy.is_empty() {
            self.touch();
        }
        Duration::from_millis(now_ms().saturating_sub(self.last_activity.load(Ordering::Relaxed)))
    }

    pub fn rooms(&self) -> Vec<String> {
        self.lock().saved.rooms.iter().cloned().collect()
    }

    pub fn chats(&self) -> Vec<Chat> {
        self.lock().saved.chats.values().cloned().collect()
    }

    pub fn chat(&self, id: &str) -> Option<Chat> {
        self.lock().saved.chats.get(id).cloned()
    }

    /// Starts a chat with one AI. When it carries on from an existing chat
    /// that is open here already, that one is returned.
    pub fn create_chat(&self, agent: &str, title: &str, past: Option<String>) -> Result<Chat> {
        if !self.live_agents().iter().any(|a| a == agent) {
            bail!("there is no AI called \"{agent}\" switched on");
        }
        let mut inner = self.lock();
        let open = inner
            .saved
            .chats
            .values()
            .find(|c| c.original && c.past == past && c.agent == agent);
        if let Some(open) = open {
            return Ok(open.clone());
        }
        if inner.saved.chats.len() >= MAX_CHATS {
            inner.drop_unused_original();
        }
        if inner.saved.chats.len() >= MAX_CHATS {
            bail!("there are already {MAX_CHATS} chats; delete some first");
        }
        let mut id = config::random_token();
        id.retain(|c| c.is_ascii_alphanumeric());
        id.truncate(10);
        let chat = Chat {
            id: format!("{CHAT_MARK}{id}"),
            agent: agent.into(),
            title: title_from(title),
            original: past.is_some(),
            past,
            updated: now_ms(),
        };
        inner.saved.chats.insert(chat.id.clone(), chat.clone());
        inner.save()?;
        drop(inner);
        self.emit(Event::Changed);
        Ok(chat)
    }

    /// Takes over the names that chats have in their own app now.
    pub fn rename_originals(&self, agent: &str, list: &[crate::past::Past]) {
        let mut inner = self.lock();
        let mut changed = false;
        for chat in inner.saved.chats.values_mut() {
            let same = |p: &&crate::past::Past| Some(&p.id) == chat.past.as_ref();
            if chat.original
                && chat.agent == agent
                && let Some(now) = list.iter().find(same)
                && now.title != chat.title
            {
                chat.title = now.title.clone();
                changed = true;
            }
        }
        if changed {
            let _ = inner.save();
            drop(inner);
            self.emit(Event::Changed);
        }
    }

    /// The chat that is open here for one in an app.
    pub fn original(&self, id: &str) -> Option<Chat> {
        let (agent, past) = crate::past::in_app(id)?;
        self.chats()
            .into_iter()
            .find(|c| c.original && c.agent == agent && c.past.as_deref() == Some(past))
    }

    /// The key of a chat, for the tools of the AI in it.
    pub fn chat_key(&self, id: &str) -> String {
        let mut keys = self.chat_keys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((key, _)) = keys.iter().find(|(_, chat)| *chat == id) {
            return key.clone();
        }
        let key = config::random_token();
        keys.insert(key.clone(), id.into());
        key
    }

    pub fn chat_of_key(&self, key: &str) -> Option<Chat> {
        let keys = self.chat_keys.lock().unwrap_or_else(|e| e.into_inner());
        let id = keys.get(key)?.clone();
        drop(keys);
        self.chat(&id)
    }

    /// Called before one chat asks another. Refuses when they would end up
    /// waiting for each other, and when the AIs have gone on for too long
    /// without the person.
    pub fn wait_for_chat(&self, from: &str, to: &str) -> Result<Waiting<'_>> {
        let mut inner = self.lock();
        let wait = inner.wait(from, to)?;
        let left = inner.budget.get(from).copied().unwrap_or(0);
        if left == 0 {
            bail!(
                "the AIs have sent each other enough messages for now; the person has to say something in this chat first"
            );
        }
        inner.budget.insert(from.into(), left - 1);
        inner.allow_turns(to, left - 1);
        inner.waits.push(wait.clone());
        Ok(Waiting(self, wait))
    }

    /// The same for a chat in its own app, where the person asked for it.
    pub fn app_waits_for_chat(&self, from: &str, to: &str) -> Result<Waiting<'_>> {
        let mut inner = self.lock();
        let wait = inner.wait(from, to)?;
        inner.waits.push(wait.clone());
        Ok(Waiting(self, wait))
    }

    /// An app that is not a chat here sends a message to one.
    pub fn allow_turns(&self, chat: &str) {
        let turns = self.config().max_ai_turns.saturating_sub(1);
        self.lock().allow_turns(chat, turns);
    }

    /// A line in a chat about what its AI does elsewhere. The AI is not shown it.
    pub fn trace(&self, room: &str, text: String, chat: &str) {
        let mut inner = self.lock();
        if inner.saved.chats.contains_key(room) {
            let _ = self.say(&mut inner, room, text, None, Some(chat));
        }
    }

    /// Whether a message went from this chat to another one since then.
    pub fn sent_from(&self, room: &str, since: u64) -> bool {
        let messages = self.messages_after(room, since, usize::MAX);
        messages
            .iter()
            .any(|m| m.kind == Kind::System && m.chat.is_some())
    }

    pub fn create_room(&self, name: &str) -> Result<String> {
        let name = clean_room(name)?;
        let mut inner = self.lock();
        if inner.saved.rooms.len() >= MAX_ROOMS {
            bail!("there are already {MAX_ROOMS} rooms");
        }
        if inner.saved.rooms.insert(name.clone()) {
            inner.save()?;
            drop(inner);
            self.emit(Event::Changed);
        }
        Ok(name)
    }

    /// Removes a room and everything said in it. `main` is emptied instead.
    pub fn delete_room(&self, name: &str) -> Result<()> {
        let name = self.key_of(name)?;
        self.agents.forget_room(&name);
        self.chat_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, chat| *chat != name);
        let mut inner = self.lock();
        let gone = inner.saved.chats.remove(&name);
        if let Some(past) = gone
            .filter(|chat| !chat.original)
            .and_then(|chat| chat.past)
        {
            crate::past::let_go(&past);
        }
        inner.discussions.remove(&name);
        inner.budget.remove(&name);
        inner.messages.remove(&name);
        inner.saved.runs.remove(&name);
        inner.stop_before_now(&name);
        if name != MAIN_ROOM {
            inner.saved.rooms.remove(&name);
        }
        for rooms in inner.saved.cursors.values_mut() {
            rooms.remove(&name);
        }
        inner.save()?;
        inner.rewrite_log()?;
        self.emit(Event::Cleared { room: name.clone() });
        self.emit(Event::Run {
            room: name,
            run: None,
        });
        drop(inner);
        self.emit(Event::Changed);
        Ok(())
    }

    pub fn messages_after(&self, room: &str, after: u64, limit: usize) -> Vec<Message> {
        let inner = self.lock();
        let Some(all) = inner.messages.get(room) else {
            return vec![];
        };
        let start = all.partition_point(|m| m.id <= after);
        let start = start.max(all.len().saturating_sub(limit));
        all[start..].to_vec()
    }

    pub fn message(&self, room: &str, id: u64) -> Option<Message> {
        self.messages_after(room, id.saturating_sub(1), usize::MAX)
            .into_iter()
            .find(|m| m.id == id)
    }

    /// The number of the newest message.
    pub fn last_message(&self, room: &str) -> u64 {
        let inner = self.lock();
        let last = inner.messages.get(room).and_then(|all| all.last());
        last.map_or(0, |m| m.id)
    }

    pub fn is_busy(&self, room: &str, agent: &str) -> bool {
        self.lock()
            .busy
            .contains(&(room.to_string(), agent.to_string()))
    }

    /// Whether a chat is working on a message that another AI sent.
    pub fn answers_an_ai(&self, chat: &Chat) -> bool {
        if !self.is_busy(&chat.id, &chat.agent) {
            return false;
        }
        let inner = self.lock();
        let messages = inner.messages.get(&chat.id).map_or(&[][..], Vec::as_slice);
        let answered = messages.iter().filter_map(|m| m.reply_to).max();
        messages
            .iter()
            .find(|m| m.via != Via::Hub && Some(m.id) > answered)
            .is_some_and(|m| m.kind == Kind::Ai)
    }

    pub fn busy(&self) -> Vec<(String, String)> {
        self.lock().busy.iter().cloned().collect()
    }

    pub fn set_busy(&self, room: &str, agent: &str, busy: bool, upto: u64) {
        let key = (room.to_string(), agent.to_string());
        {
            let mut inner = self.lock();
            if busy {
                inner.busy.insert(key);
            } else {
                inner.busy.remove(&key);
            }
        }
        self.emit(Event::Status {
            room: room.into(),
            agent: agent.into(),
            busy,
            upto,
        });
    }

    /// The AIs the hub runs that are switched on.
    pub fn live_agents(&self) -> Vec<String> {
        self.config()
            .agents
            .iter()
            .filter(|(_, a)| a.enabled)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Settles which name a connected app speaks under. Nobody gets to post
    /// as the person or as one of the hub's own AIs, and the same app on
    /// another computer gets that computer's name added.
    pub fn app_name(&self, wanted: &str, computer: Option<&str>) -> Result<String> {
        let name = clean_name(wanted)?.to_lowercase().replace(' ', "-");
        if let Some(computer) = computer {
            let computer: String = computer
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-')
                .take(24)
                .collect();
            // A name that an app picks cannot contain an @.
            return Ok(match computer.is_empty() {
                true => format!("{name}@guest"),
                false => format!("{name}@{computer}"),
            });
        }
        let mut name = name;
        let config = self.config();
        if config.agents.contains_key(&name) {
            name.push_str("-app");
        }
        if name == config.human_name.to_lowercase() || name == "human" || name == "partyline" {
            bail!("the name \"{name}\" is taken, please use another");
        }
        Ok(name)
    }

    pub fn seen_app(&self, name: &str) {
        let is_new = self
            .lock()
            .apps
            .insert(name.to_string(), Instant::now())
            .is_none();
        self.touch();
        if is_new {
            self.emit(Event::Changed);
        }
    }

    pub fn apps(&self) -> Vec<Participant> {
        self.lock()
            .apps
            .iter()
            .map(|(name, at)| Participant {
                name: name.clone(),
                seen: at.elapsed().as_secs(),
            })
            .collect()
    }

    /// Adds a message and wakes whichever AIs should answer it. Returns the
    /// message and the AIs that were woken.
    /// What the messages of a room or chat are kept under.
    fn key_of(&self, room: &str) -> Result<String> {
        if !is_chat(room) {
            return clean_room(room);
        }
        if !self.lock().saved.chats.contains_key(room) {
            bail!("that chat is no longer there");
        }
        Ok(room.into())
    }

    pub fn post(self: &Arc<Self>, new: NewMessage) -> Result<(Message, Vec<String>)> {
        let room = self.key_of(&new.room)?;
        let chat = self.chat(&room);
        if chat.is_some() && (new.guest || new.discuss > 0 || new.pipeline.is_some()) {
            bail!("that only works in a room");
        }
        if new.text.trim().is_empty() {
            bail!("the message is empty");
        }
        if new.text.len() > MAX_TEXT {
            bail!("the message is too long (over {MAX_TEXT} bytes)");
        }
        let config = self.config();
        let live = self.live_agents();
        let pipeline = match &new.pipeline {
            None => None,
            Some(name) => {
                let found = config.pipelines.iter().find(|p| p.is_called(name));
                let Some(found) = found else {
                    bail!("there is no pipeline called \"{}\"", name.trim());
                };
                if let Some(off) = found.steps.iter().find(|s| !live.contains(&s.agent)) {
                    bail!("this pipeline needs {}, which is switched off", off.agent);
                }
                Some(found.clone())
            }
        };
        let mut wake: Vec<String> = new
            .to
            .iter()
            .map(|t| t.to_lowercase())
            .chain(mentions(&new.text, live.iter()))
            .filter(|t| live.contains(t) && *t != new.from)
            .collect();
        wake.sort();
        wake.dedup();
        if let Some(chat) = &chat {
            wake.clear();
            // Everything in a chat is for its own AI.
            if new.kind != Kind::System && new.via != Via::Hub {
                if !live.contains(&chat.agent) {
                    bail!("{} is switched off in Settings", chat.agent);
                }
                wake.push(chat.agent.clone());
            }
        }

        let mut notice = None;
        let mut inner = self.lock();
        let run = inner.saved.runs.get(&room);
        if run.is_some() && (new.discuss > 0 || pipeline.is_some()) {
            bail!("a pipeline is still going in this room; stop it first or use another room");
        }
        // Words from the person about a step that waits for them go to the AI
        // that did it, unless they are clearly for another one.
        let changes = run
            .filter(|run| run.state == RunState::Check && new.kind == Kind::Human)
            .map(|run| run.step().agent.clone())
            .filter(|agent| live.contains(agent))
            .filter(|agent| {
                let named = mentions(&new.text, live.iter());
                named.is_empty() || named.contains(agent)
            });
        if let Some(agent) = &changes {
            wake = vec![agent.clone()];
        }
        let answers = match (&pipeline, new.discuss) {
            (Some(pipeline), _) => {
                wake.clear();
                pipeline.steps.len()
            }
            (None, 0) => wake.len(),
            (None, turns) => turns.min(20) as usize,
        };
        // Set when this message is what the step of a pipeline waits for.
        let step = inner
            .saved
            .runs
            .get(&room)
            .filter(|run| {
                (new.kind, new.via) == (Kind::Ai, Via::Hub)
                    && run.waits_for(&new.from, new.reply_to.unwrap_or(0))
            })
            .map(Run::mark);
        if new.guest {
            inner.guest_posts.add(1, GUEST_POST_LIMIT)?;
            inner.guest_asks.add(answers, GUEST_ASK_LIMIT)?;
        } else if new.via == Via::Mcp {
            inner.asks.add(answers, ASK_LIMIT)?;
        }
        if chat.is_none() && !inner.saved.rooms.contains(&room) {
            // An AI that was still writing when its room was deleted must not
            // bring the room back.
            if new.via == Via::Hub {
                bail!("the room was deleted");
            }
            if inner.saved.rooms.len() >= MAX_ROOMS {
                bail!("there are already {MAX_ROOMS} rooms");
            }
            inner.saved.rooms.insert(room.clone());
            inner.save()?;
            self.emit(Event::Changed);
        }
        match (new.kind, new.via) {
            (Kind::Human, _) => {
                inner.budget.insert(room.clone(), config.max_ai_turns);
                inner.discussions.remove(&room);
                if new.discuss > 0 {
                    let order: Vec<String> = if wake.len() >= 2 {
                        wake.clone()
                    } else {
                        live.clone()
                    };
                    if order.len() < 2 {
                        bail!("a discussion needs at least two AIs switched on");
                    }
                    wake = vec![order[0].clone()];
                    let talk = Discussion {
                        speaker: order[0].clone(),
                        after: inner.next_id,
                        order,
                        left: new.discuss.min(20),
                    };
                    inner.discussions.insert(room.clone(), talk);
                }
            }
            (Kind::Ai, Via::Hub) => {
                if inner.saved.runs.contains_key(&room) {
                    // The steps say who is next, not the AIs.
                    wake.clear();
                } else if inner.discussions.contains_key(&room) {
                    wake = inner.next_in_discussion(&room, &new.from, new.reply_to, &live);
                } else if !wake.is_empty() {
                    let left = inner.budget.entry(room.clone()).or_insert(0);
                    let allowed = (*left as usize).min(wake.len());
                    *left -= allowed as u32;
                    if allowed < wake.len() {
                        wake.truncate(allowed);
                        notice = Some(format!(
                            "The AIs have used their {} turns of talking to each other. Say something to let them carry on.",
                            config.max_ai_turns
                        ));
                    }
                }
            }
            (Kind::System, _) => wake.clear(),
            _ => {}
        }
        let message = inner.append(Message {
            id: 0,
            room: room.clone(),
            from: new.from,
            kind: new.kind,
            via: new.via,
            text: new.text,
            to: new.to,
            reply_to: new.reply_to,
            ts: now_ms(),
            session: new.session,
            step: step.clone(),
            chat: new.chat,
        })?;
        if let Some(chat) = inner.saved.chats.get_mut(&room) {
            chat.updated = message.ts;
            if chat.title.is_empty() {
                chat.title = title_from(&message.text);
                inner.save()?;
                self.emit(Event::Changed);
            }
        }
        // Sent while the lock is held, so that windows get messages in order.
        self.emit(Event::Message {
            message: message.clone(),
        });
        let mut trigger = message.id;
        if let Some(pipeline) = pipeline {
            inner.discussions.remove(&room);
            let run = Run::new(pipeline, message.id);
            inner.saved.runs.insert(room.clone(), run);
            if let Some((agent, id)) = self.give_step(&mut inner, &room) {
                wake = vec![agent];
                trigger = id;
            }
        } else if changes.is_some() {
            if let Some(run) = inner.saved.runs.get_mut(&room) {
                run.state = RunState::Working;
                run.after = message.id;
            }
            self.run_changed(&mut inner, &room);
        } else if step.is_some()
            && let Some((agent, id)) = self.step_done(&mut inner, &room)
        {
            wake = vec![agent];
            trigger = id;
        }
        drop(inner);
        self.touch();
        for agent in &wake {
            self.agents.wake(self, &room, agent, trigger);
        }
        if let Some(text) = notice {
            self.notice(&room, text, None);
        }
        Ok((message, wake))
    }

    /// Posts a line from Partyline itself. `about` names the AI that failed and
    /// the message it failed on.
    pub fn notice(self: &Arc<Self>, room: &str, text: String, about: Option<(&str, u64)>) {
        let _ = self.post(NewMessage {
            room: room.into(),
            from: "partyline".into(),
            kind: Kind::System,
            via: Via::Hub,
            text,
            session: None,
            to: about.iter().map(|(agent, _)| agent.to_string()).collect(),
            reply_to: about.map(|(_, id)| id),
            discuss: 0,
            pipeline: None,
            chat: None,
            guest: false,
        });
    }

    /// An AI could not do its part. A discussion ends with that; a pipeline
    /// waits until the person tries again.
    pub fn gave_up(&self, room: &str, agent: &str, upto: u64) {
        let mut inner = self.lock();
        inner.discussions.remove(room);
        if let Some(run) = inner.saved.runs.get_mut(room)
            && run.waits_for(agent, upto)
        {
            run.state = RunState::Failed;
            self.run_changed(&mut inner, room);
        }
    }

    pub fn runs(&self) -> BTreeMap<String, Run> {
        self.lock().saved.runs.clone()
    }

    pub fn run_in(&self, room: &str) -> Option<Run> {
        self.lock().saved.runs.get(room).cloned()
    }

    /// The person is content with a step, or wants a failed one tried again.
    /// `after` says which moment they were looking at, so that pressing twice
    /// does not skip a step.
    /// The message with the task that an AI has to do now, if there is one.
    pub fn task_for(&self, room: &str, agent: &str) -> Option<u64> {
        let run = self.run_in(room)?;
        let due = run.state == RunState::Working && run.step().agent == agent;
        due.then_some(run.after)
    }

    /// Whether an AI could not start because the original of its chat is gone.
    /// Then the chat goes on without it.
    pub async fn lost_past(self: &Arc<Self>, room: &str, problem: &anyhow::Error) -> bool {
        let Some(chat) = self.chat(room) else {
            return false;
        };
        let config = self.config().agents.remove(&chat.agent);
        let Some(config) = config.filter(|_| chat.past.is_some()) else {
            return false;
        };
        if !crate::past::is_gone(&config, &chat, &format!("{problem:#}")).await {
            return false;
        }
        let mut inner = self.lock();
        match inner.saved.chats.get_mut(room) {
            Some(chat) if chat.past.is_some() => {
                chat.past = None;
                chat.original = false;
            }
            _ => return false,
        }
        let _ = inner.save();
        drop(inner);
        self.emit(Event::Changed);
        let text = format!(
            "The original chat is no longer in the {0} app. {0} only knows what was said here.",
            config.label
        );
        self.notice(room, text, None);
        true
    }

    pub fn continue_run(self: &Arc<Self>, room: &str, after: u64, guest: bool) -> Result<()> {
        let room = clean_room(room)?;
        let mut inner = self.lock();
        let waiting = inner
            .saved
            .runs
            .get(&room)
            .filter(|run| run.after == after && run.state != RunState::Working);
        let Some(run) = waiting else {
            bail!("the pipeline has already moved on");
        };
        let done = run.state == RunState::Check;
        if guest && !(done && run.is_last()) {
            inner.guest_asks.add(1, GUEST_ASK_LIMIT)?;
        }
        let next = if done {
            self.next_step(&mut inner, &room)
        } else {
            self.give_step(&mut inner, &room)
        };
        drop(inner);
        self.touch();
        if let Some((agent, id)) = next {
            self.agents.wake(self, &room, &agent, id);
        }
        Ok(())
    }

    /// The AI has answered the current step.
    fn step_done(&self, inner: &mut Inner, room: &str) -> Option<(String, u64)> {
        let run = inner.saved.runs.get_mut(room)?;
        if run.step().check {
            run.state = RunState::Check;
            self.run_changed(inner, room);
            return None;
        }
        self.next_step(inner, room)
    }

    fn next_step(&self, inner: &mut Inner, room: &str) -> Option<(String, u64)> {
        let run = inner.saved.runs.get_mut(room)?;
        if !run.is_last() {
            run.at += 1;
            return self.give_step(inner, room);
        }
        let text = format!("\"{}\" is done.", run.name);
        inner.saved.runs.remove(room);
        let _ = self.say(inner, room, text, None, None);
        self.run_changed(inner, room);
        None
    }

    /// Writes the task of the current step in the room. Returns the AI to wake
    /// and the message to wake it with.
    fn give_step(&self, inner: &mut Inner, room: &str) -> Option<(String, u64)> {
        let run = inner.saved.runs.get(room)?;
        let (step, mark) = (run.step().clone(), run.mark());
        let ready = self.live_agents().contains(&step.agent);
        let given = if ready {
            self.say(inner, room, step.task, Some((&step.agent, mark)), None)
        } else {
            let text = format!("{} is switched off, so this step has to wait.", step.agent);
            let _ = self.say(inner, room, text, None, None);
            None
        };
        let run = inner.saved.runs.get_mut(room)?;
        match given {
            Some(id) => {
                run.state = RunState::Working;
                run.after = id;
            }
            None => run.state = RunState::Failed,
        }
        self.run_changed(inner, room);
        given.map(|id| (step.agent, id))
    }

    /// A line from Partyline itself, for when the room is locked already.
    fn say(
        &self,
        inner: &mut Inner,
        room: &str,
        text: String,
        step: Option<(&str, Mark)>,
        chat: Option<&str>,
    ) -> Option<u64> {
        let message = inner
            .append(Message {
                id: 0,
                room: room.into(),
                from: "partyline".into(),
                kind: Kind::System,
                via: Via::Hub,
                text,
                to: step.iter().map(|(agent, _)| agent.to_string()).collect(),
                reply_to: None,
                ts: now_ms(),
                session: None,
                step: step.map(|(_, mark)| mark),
                chat: chat.map(str::to_string),
            })
            .ok()?;
        let id = message.id;
        self.emit(Event::Message { message });
        Some(id)
    }

    fn run_changed(&self, inner: &mut Inner, room: &str) {
        // A run that is not saved only gets lost in a restart.
        let _ = inner.save();
        self.emit(Event::Run {
            room: room.into(),
            run: inner.saved.runs.get(room).cloned(),
        });
    }

    /// Whether the person pressed stop after this message was written.
    pub fn is_stopped(&self, room: &str, message: u64) -> bool {
        let inner = self.lock();
        inner.stopped.get(room).is_some_and(|id| message < *id)
    }

    /// Stops every AI in the room, including ones waiting for their turn.
    pub fn stop(&self, room: &str) {
        {
            let mut inner = self.lock();
            inner.discussions.remove(room);
            inner.budget.remove(room);
            inner.stop_before_now(room);
            if inner.saved.runs.remove(room).is_some() {
                self.run_changed(&mut inner, room);
            }
        }
        self.agents.stop_room(room);
    }

    /// Messages an app has not read yet. Its own messages are left out.
    pub fn unread(&self, app: &Reader, room: &str, limit: usize) -> Result<Vec<Message>> {
        let mut inner = self.lock();
        let cursor = inner.cursor(app, room);
        let Some(all) = inner.messages.get(room) else {
            return Ok(vec![]);
        };
        let start = all.partition_point(|m| m.id <= cursor);
        // The oldest unread come first, so nothing is skipped when there are
        // more than fit in one answer.
        let batch: Vec<Message> = all[start..]
            .iter()
            .filter(|m| !app.wrote(m))
            .take(limit)
            .cloned()
            .collect();
        if let Some(last) = batch.last() {
            inner.set_cursor(app, room, last.id)?;
        }
        Ok(batch)
    }

    /// Puts an app that is new to a room a little way back in its history
    /// instead of at the very beginning.
    pub fn enter(&self, app: &Reader, room: &str, back: usize) -> Result<()> {
        let mut inner = self.lock();
        let known = inner
            .saved
            .cursors
            .get(&app.key())
            .is_some_and(|rooms| rooms.contains_key(room));
        if known {
            return Ok(());
        }
        // A new run of an app carries on where the last one stopped reading.
        let cursor = match inner.saved.cursors.get(&app.name) {
            Some(rooms) if rooms.contains_key(room) => rooms[room],
            _ => inner
                .messages
                .get(room)
                .and_then(|all| all.len().checked_sub(back + 1).map(|i| all[i].id))
                .unwrap_or(0),
        };
        inner.set_cursor(app, room, cursor)
    }

    pub fn unread_count(&self, app: &Reader, room: &str) -> usize {
        let inner = self.lock();
        let cursor = inner.cursor(app, room);
        inner.messages.get(room).map_or(0, |all| {
            all[all.partition_point(|m| m.id <= cursor)..]
                .iter()
                .filter(|m| !app.wrote(m))
                .count()
        })
    }
}

/// An original goes by its name in the app, because it can be waiting without
/// being open here.
fn name_when_waiting(chats: &BTreeMap<String, Chat>, id: &str) -> String {
    let chat = chats.get(id).filter(|c| c.original);
    let past = chat.and_then(|c| Some(crate::past::app_id(&c.agent, c.past.as_ref()?)));
    past.unwrap_or_else(|| id.to_string())
}

/// Whether a chat waits for another one, also through others in between.
fn waits_for(waits: &[(String, String)], chat: &str, other: &str) -> bool {
    let mut behind = vec![chat];
    let mut at = 0;
    while let Some(&next) = behind.get(at) {
        if next == other {
            return true;
        }
        for (waiting, on) in waits {
            if waiting == next && !behind.contains(&on.as_str()) {
                behind.push(on);
            }
        }
        at += 1;
    }
    false
}

fn open_log() -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(log_path()).context("opening the message log")
}

impl Inner {
    fn save(&self) -> Result<()> {
        config::write_private(&state_path(), &serde_json::to_vec(&self.saved)?)
    }

    /// Chats from the apps that were only looked at are no loss: they are in
    /// the app, and in the list of its chats.
    fn drop_unused_original(&mut self) {
        let Inner {
            saved, messages, ..
        } = self;
        let unused = saved
            .chats
            .values()
            .filter(|c| c.original && messages.get(&c.id).is_none_or(Vec::is_empty));
        if let Some(id) = unused.min_by_key(|c| c.updated).map(|c| c.id.clone()) {
            saved.chats.remove(&id);
        }
    }

    /// One chat that is about to wait for another.
    fn wait(&self, from: &str, to: &str) -> Result<(String, String)> {
        let chats = &self.saved.chats;
        let (from, to) = (name_when_waiting(chats, from), name_when_waiting(chats, to));
        if waits_for(&self.waits, &to, &from) {
            bail!(
                "that chat is waiting for an answer from this one, so say it in your answer instead"
            );
        }
        Ok((from, to))
    }

    fn allow_turns(&mut self, room: &str, turns: u32) {
        let left = self.budget.entry(room.into()).or_insert(0);
        *left = (*left).max(turns);
    }

    fn stop_before_now(&mut self, room: &str) {
        self.stopped.insert(room.into(), self.next_id);
    }

    fn append(&mut self, mut message: Message) -> Result<Message> {
        message.id = self.next_id;
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        self.log
            .write_all(&line)
            .context("saving the message to disk")?;
        self.next_id += 1;
        self.messages
            .entry(message.room.clone())
            .or_default()
            .push(message.clone());
        Ok(message)
    }

    fn rewrite_log(&mut self) -> Result<()> {
        let mut all: Vec<&Message> = self.messages.values().flatten().collect();
        all.sort_by_key(|m| m.id);
        let mut bytes = Vec::new();
        for message in all {
            serde_json::to_writer(&mut bytes, message)?;
            bytes.push(b'\n');
        }
        // Windows will not replace a file that is still open, so the handle is
        // pointed at a throwaway first.
        let scratch = config::home().join("messages.swap");
        self.log = File::create(&scratch)?;
        let written = config::write_private(&log_path(), &bytes);
        self.log = open_log()?;
        let _ = std::fs::remove_file(&scratch);
        written
    }

    fn cursor(&self, app: &Reader, room: &str) -> u64 {
        let of = |key: &str| self.saved.cursors.get(key)?.get(room).copied();
        of(&app.key()).or_else(|| of(&app.name)).unwrap_or(0)
    }

    fn set_cursor(&mut self, app: &Reader, room: &str, id: u64) -> Result<()> {
        let cursors = &mut self.saved.cursors;
        cursors
            .entry(app.key())
            .or_default()
            .insert(room.into(), id);
        // How far the app has read in any of its runs.
        let any = cursors.entry(app.name.clone()).or_default();
        let any = any.entry(room.into()).or_default();
        *any = id.max(*any);
        // Every run of an app leaves a place mark behind. The ones that have
        // not moved for longest are dropped.
        while cursors.len() > MAX_CURSORS {
            let key = app.key();
            let oldest = cursors
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, rooms)| rooms.values().max().copied())
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest else { break };
            cursors.remove(&oldest);
        }
        self.save()
    }

    /// Hands the turn on. An answer that belongs to something said before the
    /// discussion does not count as a turn.
    fn next_in_discussion(
        &mut self,
        room: &str,
        from: &str,
        reply_to: Option<u64>,
        live: &[String],
    ) -> Vec<String> {
        let id = self.next_id;
        let Some(talk) = self.discussions.get_mut(room) else {
            return vec![];
        };
        if talk.speaker != from || reply_to < Some(talk.after) {
            return vec![];
        }
        talk.left = talk.left.saturating_sub(1);
        talk.order.retain(|a| live.contains(a) || a == from);
        let at = talk.order.iter().position(|a| a == from).unwrap_or(0);
        if talk.left == 0 || talk.order.len() < 2 {
            self.discussions.remove(room);
            return vec![];
        }
        talk.speaker = talk.order[(at + 1) % talk.order.len()].clone();
        talk.after = id;
        vec![talk.speaker.clone()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_need_a_whole_name() {
        let names = ["claude".to_string(), "chatgpt".to_string()];
        let find = |text: &str| mentions(text, names.iter());
        assert_eq!(find("hey @Claude, look"), ["claude"]);
        assert_eq!(find("@chatgpt @claude"), ["claude", "chatgpt"]);
        assert!(find("@claude-app are you there").is_empty());
        assert!(find("mail me@claude or claude").is_empty());
        assert_eq!(find("(@claude)"), ["claude"]);
    }

    #[test]
    fn chats_cannot_wait_for_each_other() {
        let waits = [("a", "b"), ("b", "c"), ("x", "b"), ("c", "c")];
        let waits = waits.map(|(a, b)| (a.to_string(), b.to_string()));
        assert!(waits_for(&waits, "a", "a"));
        assert!(waits_for(&waits, "a", "c"));
        assert!(!waits_for(&waits, "c", "a"));
        assert!(!waits_for(&waits, "a", "x"));
        assert!(!waits_for(&[], "a", "b"));
    }

    #[test]
    fn a_chat_in_its_app_and_the_same_one_here_are_one_chat() {
        let chat = |id: &str, original: bool| Chat {
            id: id.into(),
            agent: "claude".into(),
            title: String::new(),
            past: Some("abc".into()),
            original,
            updated: 0,
        };
        let chats = [("chat:here", true), ("chat:copy", false)];
        let chats = chats.map(|(id, original)| (id.to_string(), chat(id, original)));
        let chats = BTreeMap::from(chats);
        let name = |id: &str| name_when_waiting(&chats, id);
        // The person asks from the app, and the chat that is asked asks back.
        let waits = [(name("app:claude:abc"), name("chat:other"))];
        assert!(waits_for(&waits, &name("chat:here"), &name("chat:other")));
        assert!(!waits_for(&waits, &name("chat:copy"), &name("chat:other")));
    }

    #[test]
    fn room_names_are_tidied() {
        assert!(
            clean_room("chat:abc").is_err(),
            "a room can pass for a chat"
        );
        assert_eq!(clean_room(" #My Room ").unwrap(), "my-room");
        assert!(clean_room("").is_err());
        assert!(clean_room("../etc").is_err());
        assert!(clean_room(&"a".repeat(41)).is_err());
    }
}
