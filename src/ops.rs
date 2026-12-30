//! What a connected AI app can do. The same operations are used by an app that
//! talks MCP to the hub directly and by the small `partyline mcp` helper.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::config::{AgentConfig, AgentKind};
use crate::hub::{
    Chat, Event, GUEST_MARK, Hub, Kind, MAIN_ROOM, Message, NewMessage, Reader, Via, clean_room,
    is_chat,
};
use crate::past;
use crate::pipeline::RunState;

/// ChatGPT gives up on a tool after 60 seconds, so waiting stops before that.
pub const LONGEST_WAIT: u64 = 50;
const HISTORY: usize = 30;
const MOST_CHATS: usize = 80;
const FEW_CHATS: usize = 20;
/// How long one chat waits for another.
const CHAT_WAIT: Duration = Duration::from_secs(240);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Rooms,
    Send {
        room: Option<String>,
        text: String,
        #[serde(default)]
        to: Vec<String>,
    },
    Read {
        room: Option<String>,
        limit: Option<usize>,
    },
    Wait {
        room: Option<String>,
        seconds: Option<u64>,
    },
    Pipeline {
        name: String,
        input: String,
        room: Option<String>,
        seconds: Option<u64>,
    },
    Chats,
    MessageChat {
        chat: String,
        text: String,
    },
    /// The answer to a message that took too long the first time.
    ChatAnswer {
        chat: String,
        message: u64,
    },
    Ask {
        who: String,
        question: String,
        room: Option<String>,
        seconds: Option<u64>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Call {
    pub app: String,
    /// Which run of the app this is.
    #[serde(default)]
    pub session: Option<String>,
    /// The chat in that app, when the app says which one it is.
    #[serde(default)]
    pub from_chat: Option<String>,
    #[serde(flatten)]
    pub op: Op,
}

fn show(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "from": m.from,
                "is": match m.kind {
                    Kind::Human if m.from.ends_with(GUEST_MARK) => "visitor",
                    Kind::Human => "person",
                    Kind::Ai => "ai",
                    Kind::System => "notice",
                },
                "text": m.text,
            })
        })
        .collect()
}

/// `computer` is set when the app is on a computer that joined this one.
pub async fn run(hub: &Arc<Hub>, call: Call, computer: Option<&str>) -> Result<Value> {
    let name = hub.app_name(&call.app, computer)?;
    hub.seen_app(&name);
    let session: Option<String> = call.session.map(|s| {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .take(16)
            .collect()
    });
    let own = call.from_chat.filter(|chat| {
        past::in_app(chat).is_some_and(|(agent, id)| {
            past::check_id(id).is_ok() && hub.config().agents.contains_key(agent)
        })
    });
    let app = Reader {
        name: name.clone(),
        session: session.clone(),
    };
    let room_of = |room: Option<String>| clean_room(room.as_deref().unwrap_or(MAIN_ROOM));
    match call.op {
        Op::Rooms => {
            let rooms: Vec<Value> = hub
                .rooms()
                .iter()
                .map(|room| json!({ "room": room, "unread": hub.unread_count(&app, room) }))
                .collect();
            let config = hub.config();
            let answers: Vec<Value> = config
                .agents
                .iter()
                .filter(|(_, a)| a.enabled)
                .map(|(id, a)| json!({ "name": id, "label": a.label }))
                .collect();
            let pipelines: Vec<Value> = config
                .pipelines
                .iter()
                .map(|p| {
                    let steps: Vec<String> = p
                        .steps
                        .iter()
                        .map(|s| format!("{}: {}", s.agent, s.task))
                        .collect();
                    json!({ "name": p.name, "steps": steps })
                })
                .collect();
            let apps: Vec<Value> = hub
                .apps()
                .iter()
                .filter(|p| p.name != name)
                .map(|p| json!({ "name": p.name, "last_active_seconds_ago": p.seen }))
                .collect();
            Ok(json!({
                "you_are": name,
                "person": config.human_name,
                "rooms": rooms,
                "answers_right_away": answers,
                "answers_when_it_next_checks": apps,
                "pipelines": pipelines,
            }))
        }
        Op::Send { room, text, to } => {
            let room = room_of(room)?;
            hub.enter(&app, &room, HISTORY)?;
            let (message, woken) = hub.post(NewMessage {
                room: room.clone(),
                from: name,
                kind: Kind::Ai,
                via: Via::Mcp,
                text,
                session,
                to,
                reply_to: None,
                discuss: 0,
                pipeline: None,
                chat: None,
                guest: computer.is_some(),
            })?;
            Ok(json!({ "sent": message.id, "room": room, "will_answer_now": woken }))
        }
        Op::Read { room, limit } => {
            let room = room_of(room)?;
            hub.enter(&app, &room, HISTORY)?;
            let limit = limit.unwrap_or(50).clamp(1, 200);
            let messages = hub.unread(&app, &room, limit)?;
            Ok(json!({
                "room": room,
                "messages": show(&messages),
                "still_unread": hub.unread_count(&app, &room),
            }))
        }
        Op::Wait { room, seconds } => {
            let room = room_of(room)?;
            hub.enter(&app, &room, HISTORY)?;
            let until = deadline(seconds);
            // Listening starts before looking, so nothing slips in between.
            let mut events = hub.events.subscribe();
            loop {
                let messages = hub.unread(&app, &room, 50)?;
                if !messages.is_empty() || Instant::now() >= until {
                    return Ok(json!({ "room": room, "messages": show(&messages) }));
                }
                next_event(&mut events, &room, until).await;
            }
        }
        Op::Pipeline {
            name: pipeline,
            input,
            room,
            seconds,
        } => {
            let room = room_of(room)?;
            hub.enter(&app, &room, HISTORY)?;
            let until = deadline(seconds);
            let mut events = hub.events.subscribe();
            let (start, _) = hub.post(NewMessage {
                room: room.clone(),
                from: name,
                kind: Kind::Ai,
                via: Via::Mcp,
                text: input,
                session,
                to: vec![],
                reply_to: None,
                discuss: 0,
                pipeline: Some(pipeline),
                chat: None,
                guest: computer.is_some(),
            })?;
            loop {
                let run = hub.run_in(&room).filter(|r| r.started == start.id);
                let Some(run) = run else {
                    let after = hub.messages_after(&room, start.id, usize::MAX);
                    let last = after.iter().find(|m| {
                        m.kind == Kind::Ai && m.step.as_ref().is_some_and(|s| s.step == s.of)
                    });
                    let Some(last) = last else {
                        bail!("the pipeline was stopped before it was done");
                    };
                    return Ok(json!({ "room": room, "done": true, "result": last.text }));
                };
                let (at, of) = (run.at + 1, run.steps.len());
                let note = match run.state {
                    RunState::Failed => bail!(
                        "step {at} of {of} did not work. The person can try it again in the Partyline window"
                    ),
                    RunState::Check => format!(
                        "Step {at} of {of} is done and waits until the person has checked it in the Partyline window. Tell them so."
                    ),
                    RunState::Working if Instant::now() >= until => format!(
                        "Still at step {at} of {of}. Call wait_for_messages on this room to follow it."
                    ),
                    RunState::Working => {
                        next_event(&mut events, &room, until).await;
                        continue;
                    }
                };
                return Ok(json!({ "room": room, "done": false, "note": note }));
            }
        }
        Op::Ask {
            who,
            question,
            room,
            seconds,
        } => {
            let who = who.trim().trim_start_matches('@').to_lowercase();
            let live = hub.live_agents();
            if !live.contains(&who) {
                bail!(
                    "\"{who}\" cannot answer right away. These can: {}. To reach another app, use send_message; it answers when it next checks the room",
                    live.join(", ")
                );
            }
            let room = room_of(room)?;
            hub.enter(&app, &room, HISTORY)?;
            let until = deadline(seconds);
            let mut events = hub.events.subscribe();
            let (question, _) = hub.post(NewMessage {
                room: room.clone(),
                from: name,
                kind: Kind::Ai,
                via: Via::Mcp,
                text: question,
                session,
                to: vec![who.clone()],
                reply_to: None,
                discuss: 0,
                pipeline: None,
                chat: None,
                guest: computer.is_some(),
            })?;
            let outcome = answer_to(hub, &mut events, &question, &who, until, None).await?;
            Ok(match outcome {
                Some(answer) => json!({ "room": room, "from": who, "answer": answer }),
                None => json!({
                    "room": room,
                    "from": who,
                    "answer": null,
                    "note": "Still writing. Call wait_for_messages on this room to get the answer.",
                }),
            })
        }
        Op::Chats | Op::MessageChat { .. } | Op::ChatAnswer { .. } if computer.is_some() => {
            bail!("chats can only be reached from the computer they are on")
        }
        Op::Chats => Ok(list_chats(hub, own.as_deref(), MOST_CHATS).await),
        Op::MessageChat { chat, text } => {
            let (chat, fresh) = reach_chat(hub, &chat, &text).await?;
            if own.is_some() && own == original_id(&chat) {
                forget(hub, &chat, fresh);
                bail!("that is the chat you are in");
            }
            // An AI that answers another AI has to share what turns are left.
            // When it is the person who wants this, there is a new supply.
            let asker = own.as_deref().and_then(|own| hub.original(own));
            let asker = asker.filter(|own| hub.answers_an_ai(own));
            let waiting = match (&asker, &own) {
                (Some(asker), _) => hub.wait_for_chat(&asker.id, &chat.id).map(Some),
                (None, Some(own)) => hub.app_waits_for_chat(own, &chat.id).map(Some),
                (None, None) => Ok(None),
            };
            let _waiting = waiting.inspect_err(|_| forget(hub, &chat, fresh))?;
            if asker.is_none() {
                hub.allow_turns(&chat.id);
            }
            let mut events = hub.events.subscribe();
            let sent = hub.post(NewMessage {
                room: chat.id.clone(),
                from: name,
                kind: Kind::Ai,
                via: Via::Mcp,
                text,
                session,
                to: vec![],
                reply_to: None,
                discuss: 0,
                pipeline: None,
                chat: own,
                guest: false,
            });
            let (message, _) = sent.inspect_err(|_| forget(hub, &chat, fresh))?;
            let until = deadline(None);
            let answer = answer_to(hub, &mut events, &message, &chat.agent, until, None).await?;
            Ok(chat_answer(&chat, message.id, answer))
        }
        Op::ChatAnswer { chat, message } => {
            let chat = find_chat(hub, &chat)?;
            let mut events = hub.events.subscribe();
            // An app may only ask for the answer to something it said itself.
            let message = hub
                .messages_after(&chat.id, message.saturating_sub(1), usize::MAX)
                .into_iter()
                .find(|m| m.id == message && m.via == Via::Mcp && m.from == name)
                .context("there is no message of yours with that number in that chat")?;
            let waiting = own
                .as_ref()
                .map(|own| hub.app_waits_for_chat(own, &chat.id));
            let _waiting = waiting.and_then(Result::ok);
            // Nobody is working on it, for example after a restart. Between two
            // answers that is so for a moment as well, so look twice.
            for look in 0..2 {
                if answered(hub, &message, &chat.agent)?.is_some()
                    || hub.is_busy(&chat.id, &chat.agent)
                {
                    break;
                }
                if look == 1 {
                    bail!("that message was not answered; send it again if you still need to");
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            let until = deadline(None);
            let answer = answer_to(hub, &mut events, &message, &chat.agent, until, None).await?;
            Ok(chat_answer(&chat, message.id, answer))
        }
    }
}

/// What the AI in a chat can do: see the other chats and send them a message.
pub async fn run_in_chat(hub: &Arc<Hub>, own: &Chat, op: Op) -> Result<Value> {
    match op {
        Op::Chats => {
            // A model on this computer often remembers very little.
            let kind = hub.config().agents.get(&own.agent).map(|a| a.kind);
            let small = kind == Some(AgentKind::Openai);
            let most = if small { FEW_CHATS } else { MOST_CHATS };
            Ok(list_chats(hub, Some(&own.id), most).await)
        }
        Op::MessageChat { chat, text } => {
            if !hub.is_busy(&own.id, &own.agent) {
                bail!("this chat was stopped");
            }
            let (chat, fresh) = reach_chat(hub, &chat, &text).await?;
            let waiting = hub.wait_for_chat(&own.id, &chat.id);
            let _waiting = waiting.inspect_err(|_| forget(hub, &chat, fresh))?;
            let _lent = hub.agents.lend_place();
            let mut events = hub.events.subscribe();
            let label = |c: &Chat| {
                let agents = hub.config().agents;
                let agent = agents.get(&c.agent).map_or(&c.agent, |a| &a.label).clone();
                format!("{agent}, in the chat \"{}\"", c.title)
            };
            let trace = format!("To {}: {text}", label(&chat));
            let sent = hub.post(NewMessage {
                room: chat.id.clone(),
                from: label(own),
                kind: Kind::Ai,
                via: Via::Mcp,
                text,
                session: None,
                to: vec![],
                reply_to: None,
                discuss: 0,
                pipeline: None,
                chat: Some(own.id.clone()),
                guest: false,
            });
            let (message, _) = sent.inspect_err(|_| forget(hub, &chat, fresh))?;
            hub.trace(&own.id, trace, &chat.id);
            let until = Instant::now() + CHAT_WAIT;
            let asker = Some(own);
            let answer = answer_to(hub, &mut events, &message, &chat.agent, until, asker).await?;
            Ok(match answer {
                Some(answer) => {
                    json!({ "from": label(&chat), "chat": chat.id, "answer": answer })
                }
                None => json!({
                    "answer": null,
                    "note": "It is still writing. The person can read the answer in that chat when it is done.",
                }),
            })
        }
        _ => bail!("that is not available in a chat"),
    }
}

/// The name of the chat in the AI's own app, when this is that chat.
fn original_id(chat: &Chat) -> Option<String> {
    let past = chat.past.as_ref().filter(|_| chat.original)?;
    Some(past::app_id(&chat.agent, past))
}

/// A chat that a message can go to.
struct Reachable {
    id: String,
    title: String,
    agent: String,
    updated: u64,
}

fn open_chats(hub: &Hub) -> Vec<Reachable> {
    let live = hub.live_agents();
    hub.chats()
        .into_iter()
        .filter(|c| !c.title.is_empty() && live.contains(&c.agent))
        .map(|c| Reachable {
            id: c.id,
            // The original has the same name, and is the one that is meant.
            title: match c.past {
                Some(_) if !c.original => format!("{} (copy)", c.title),
                _ => c.title,
            },
            agent: c.agent,
            updated: c.updated,
        })
        .collect()
}

/// The chats in the AIs' own apps on this computer, without those that are open
/// here. An app that cannot be read does not hold up the others.
async fn app_chats(hub: &Hub) -> Vec<Reachable> {
    let config = hub.config();
    let agents = config.agents.iter().filter(|(_, a)| a.enabled);
    let lists = agents.map(async |(agent, config)| {
        let found = past::list(config).await.unwrap_or_default();
        hub.rename_originals(agent, &found);
        found.into_iter().map(move |chat| Reachable {
            id: past::app_id(agent, &chat.id),
            title: chat.title,
            agent: agent.clone(),
            updated: chat.updated,
        })
    });
    let chats = futures::future::join_all(lists).await;
    let open: Vec<String> = hub.chats().iter().filter_map(original_id).collect();
    let not_open = |c: &Reachable| !open.contains(&c.id);
    chats.into_iter().flatten().filter(not_open).collect()
}

async fn list_chats(hub: &Hub, own: Option<&str>, most: usize) -> Value {
    let agents = hub.config().agents;
    // First, because it also looks what the open ones are called now.
    let mut chats = app_chats(hub).await;
    chats.extend(open_chats(hub));
    let is_own = |c: &Reachable| {
        let original = hub.chat(&c.id).as_ref().and_then(original_id);
        Some(c.id.as_str()) == own || (own.is_some() && original.as_deref() == own)
    };
    chats.retain(|c| !is_own(c));
    chats.sort_by_key(|c| std::cmp::Reverse(c.updated));
    let older = match chats.len() > most {
        true => " There are older ones too, and message_chat finds those by their title.",
        false => "",
    };
    let chats: Vec<Value> = chats
        .iter()
        .take(most)
        .map(|c| {
            let label = agents.get(&c.agent).map_or(&c.agent, |a| &a.label);
            json!({ "chat": c.id, "title": c.title, "with": label })
        })
        .collect();
    json!({
        "chats": chats,
        "new_chat_with": hub.live_agents(),
        "note": format!("Newest first. Send to one of these with message_chat, or give it only the name of an AI to start a new chat.{older}"),
    })
}

/// The chat to send a message to. The name of an AI stands for a new chat with
/// it. A chat from an AI's own app is opened here first. The second value says whether the chat was made just now.
async fn reach_chat(hub: &Hub, wanted: &str, text: &str) -> Result<(Chat, bool)> {
    let wanted = wanted.trim();
    if let Some(chat) = hub.chat(wanted).or_else(|| hub.original(wanted)) {
        return Ok((chat, false));
    }
    if text.trim().is_empty() {
        bail!("the message is empty");
    }
    let lower = wanted.trim_start_matches('@').to_lowercase();
    let mut chats = open_chats(hub);
    let mut found = by_title(&chats, &lower, true)?;
    if found.is_none() {
        let config = hub.config();
        let mut agents = config.agents.iter().filter(|(_, a)| a.enabled);
        if let Some((agent, _)) =
            agents.find(|(id, a)| **id == lower || a.label.to_lowercase() == lower)
        {
            return Ok((hub.create_chat(agent, text, None)?, true));
        }
        chats.extend(app_chats(hub).await);
        found = match chats.iter().find(|c| c.id == wanted) {
            Some(chat) => Some(chat),
            None => match by_title(&chats, &lower, true)? {
                Some(chat) => Some(chat),
                None => {
                    // "Qwen" is the AI and not a chat that is about it.
                    let near = |a: &AgentConfig| {
                        lower.chars().count() > 2 && a.label.to_lowercase().contains(&lower)
                    };
                    let agents = config.agents.iter().filter(|(_, a)| a.enabled);
                    let near: Vec<_> = agents.filter(|(_, a)| near(a)).collect();
                    if let [(agent, _)] = near[..] {
                        return Ok((hub.create_chat(agent, text, None)?, true));
                    }
                    by_title(&chats, &lower, false)?
                }
            },
        };
    }
    let Some(found) = found else {
        bail!("there is no chat called \"{wanted}\"; list_chats shows them");
    };
    if let Some(chat) = hub.chat(&found.id) {
        return Ok((chat, false));
    }
    let id = past::in_app(&found.id).map(|(_, id)| id.to_string());
    Ok((hub.create_chat(&found.agent, &found.title, id)?, true))
}

/// The one chat with this title, or with these words in its title.
fn by_title<'a>(chats: &'a [Reachable], title: &str, whole: bool) -> Result<Option<&'a Reachable>> {
    let fits = |c: &&Reachable| {
        let this = c.title.to_lowercase();
        if whole {
            this == title
        } else {
            title.chars().count() > 2 && this.contains(title)
        }
    };
    let found: Vec<&Reachable> = chats.iter().filter(fits).collect();
    if found.len() < 2 {
        return Ok(found.first().copied());
    }
    let names = found.iter().take(8);
    let names: Vec<String> = names
        .map(|c| format!("\"{}\" with {} ({})", c.title, c.agent, c.id))
        .collect();
    bail!(
        "several chats fit \"{title}\": {}. Use the id of the right one, or ask the person which they mean",
        names.join(", ")
    )
}

/// Takes back a chat that was started for a message that could not be sent.
fn forget(hub: &Hub, chat: &Chat, fresh: bool) {
    if fresh {
        let _ = hub.delete_room(&chat.id);
    }
}

/// By id, or by title when only one chat has it.
fn find_chat(hub: &Hub, wanted: &str) -> Result<Chat> {
    let wanted = wanted.trim();
    if let Some(chat) = hub.chat(wanted).or_else(|| hub.original(wanted)) {
        return Ok(chat);
    }
    let lower = wanted.to_lowercase();
    let mut chats = hub.chats();
    chats.retain(|c| c.title.to_lowercase() == lower);
    match chats.len() {
        1 => Ok(chats.remove(0)),
        0 => bail!("there is no chat called \"{wanted}\"; list_chats shows them"),
        _ => bail!("several chats are called \"{wanted}\"; use the id from list_chats"),
    }
}

fn chat_answer(chat: &Chat, message: u64, answer: Option<String>) -> Value {
    match answer {
        Some(answer) => json!({ "chat": chat.id, "answer": answer }),
        None => json!({
            "chat": chat.id,
            "message": message,
            "answer": null,
            "note": "Still writing. Call wait_for_chat_answer with this chat and message.",
        }),
    }
}

/// What an AI has answered to a message, or an error when it could not.
fn answered(hub: &Hub, question: &Message, who: &str) -> Result<Option<String>> {
    let after = hub.messages_after(&question.room, question.id, usize::MAX);
    // In a room an answer covers everything before it. In a chat it belongs to
    // one message, and nobody else gets to see it.
    let about = |m: &&Message| {
        m.via == Via::Hub
            && if is_chat(&question.room) {
                m.reply_to == Some(question.id)
            } else {
                m.reply_to >= Some(question.id)
            }
    };
    if let Some(answer) = after.iter().filter(about).find(|m| m.from == who) {
        return Ok(Some(answer.text.clone()));
    }
    let failed = after
        .iter()
        .filter(about)
        .find(|m| m.kind == Kind::System && m.to.iter().any(|to| to == who));
    match failed {
        Some(failed) => bail!("{}", failed.text),
        None => Ok(None),
    }
}

/// Waits until an AI has answered a message. Nothing when time runs out.
/// `asker` is the chat that waits; when that is stopped, so is the waiting.
async fn answer_to(
    hub: &Hub,
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    question: &Message,
    who: &str,
    until: Instant,
    asker: Option<&Chat>,
) -> Result<Option<String>> {
    let mut over = false;
    loop {
        if let Some(answer) = answered(hub, question, who)? {
            return Ok(Some(answer));
        }
        if over || hub.is_stopped(&question.room, question.id) {
            bail!("{who} was stopped before it answered");
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        let mut pause = until;
        if let Some(asker) = asker {
            if !hub.is_busy(&asker.id, &asker.agent) {
                bail!("this chat was stopped");
            }
            pause = pause.min(Instant::now() + Duration::from_secs(1));
        }
        over = matches!(
            next_event(events, &question.room, pause).await,
            Some(Event::Status { agent, busy: false, upto, .. })
                if agent == who && upto >= question.id
        );
    }
}

fn deadline(seconds: Option<u64>) -> Instant {
    Instant::now() + Duration::from_secs(seconds.unwrap_or(45).clamp(1, LONGEST_WAIT))
}

/// Sleeps until something is said or an AI finishes in the room, or until time
/// is up.
async fn next_event(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    room: &str,
    until: Instant,
) -> Option<Event> {
    let wait = async {
        loop {
            match events.recv().await {
                Ok(event) => match &event {
                    Event::Message { message } if message.room == room => return Some(event),
                    Event::Run { room: r, .. } if r == room => return Some(event),
                    Event::Status {
                        room: r,
                        busy: false,
                        ..
                    } if r == room => return Some(event),
                    _ => {}
                },
                // Fell behind: go and look.
                Err(_) => return None,
            }
        }
    };
    tokio::time::timeout_at(until, wait).await.ok().flatten()
}
