//! Writing in a chat of the AI's own app: the original, not a copy.
//!
//! When nothing has the chat open, the AI's program carries it on for one turn.
//! When the app has it open, only the app may write in it, or what one of them
//! says is lost to the other. Then the message goes through the way each app
//! has for that: Claude Code's messages between chats, and Codex's queue. The
//! app does the turn itself, and the answer is read from the chat.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::time::Instant;

use super::{Session, chatgpt, claude};
use crate::config::{AgentConfig, AgentKind};
use crate::hub::{Chat, Hub, Kind, Message};
use crate::past::{self, Watch};

/// How often to look whether an app has answered.
const LOOK: Duration = Duration::from_millis(700);
/// An idle app takes a message within seconds. After this long, something else
/// is going on that the person should know about.
const SLOW: Duration = Duration::from_secs(25);

/// So long may a held message wait for the person. Claude Code itself forgets it
/// after about five minutes.
const HELD: Duration = Duration::from_secs(6 * 60);

/// Puts a message in the original chat and gives back the answer.
pub async fn turn(
    hub: &Arc<Hub>,
    chat: &Chat,
    config: &AgentConfig,
    message: &Message,
    mut on_text: impl FnMut(&str),
) -> Result<String> {
    let id = chat.past.as_deref().context("this chat has no original")?;
    let human = hub.config().human_name;
    let person = message.kind == Kind::Human;
    let text = if person {
        message.text.clone()
    } else {
        past::note(&sender(hub, message).await, &human, &message.text)
    };
    // It can be closed in the app just before the message gets there, or opened.
    for _ in 0..5 {
        let mut slow = Slow {
            hub,
            room: &chat.id,
            app: &config.label,
            since: Instant::now(),
            told: false,
        };
        let answer = match config.kind {
            AgentKind::Claude => {
                if let Some(open) = claude::who_has_open(config, id).await? {
                    let _lent = hub.agents.lend_place();
                    let text = if person {
                        past::note_of_person(&human, &message.text)
                    } else {
                        text.clone()
                    };
                    claude_app(config, id, open, &text, &mut slow, &mut on_text).await?
                } else {
                    let mut session = Session::open(hub, &chat.id, &chat.agent, config).await?;
                    let answer = session.turn(&text, &mut on_text).await;
                    session.close().await;
                    Some(answer?)
                }
            }
            AgentKind::Chatgpt => match Session::open(hub, &chat.id, &chat.agent, config).await {
                Ok(mut session) => {
                    let answer = session.turn(&text, &mut on_text).await;
                    session.close().await;
                    Some(answer?)
                }
                Err(e) if format!("{e:#}").contains(chatgpt::IN_USE) => {
                    // Claude Code asks the person in such a case, Codex does not.
                    if !person && chatgpt::acts_freely(config, id).await {
                        bail!(
                            "the AI in this chat may change anything on the computer without asking, so it only takes messages that {human} sends"
                        );
                    }
                    let _lent = hub.agents.lend_place();
                    chatgpt_app(config, id, &text, &mut slow).await?
                }
                Err(e) => return Err(e),
            },
            AgentKind::Openai => bail!("this AI has no chats of its own"),
        };
        if let Some(answer) = answer {
            return Ok(answer);
        }
    }
    bail!("the chat was opened and closed too often to get the message in")
}

/// Who a message is from, in words that mean something in another app.
async fn sender(hub: &Hub, message: &Message) -> String {
    let Some((agent, id)) = message.chat.as_deref().and_then(past::in_app) else {
        return message.from.clone();
    };
    let Some(config) = hub.config().agents.get(agent).cloned() else {
        return message.from.clone();
    };
    let chats = past::list(&config).await.unwrap_or_default();
    match chats.into_iter().find(|chat| chat.id == id) {
        Some(chat) => format!("{}, in the chat \"{}\"", config.label, chat.title),
        None => config.label,
    }
}

/// Tells the person once when an app does not take a message.
struct Slow<'a> {
    hub: &'a Arc<Hub>,
    room: &'a str,
    app: &'a str,
    since: Instant,
    told: bool,
}

impl Slow<'_> {
    fn check(&mut self, what: impl FnOnce(&str) -> String) {
        if !self.told && self.since.elapsed() > SLOW {
            self.told = true;
            self.hub.notice(self.room, what(self.app), None);
        }
    }
}

/// Once an app has a message, only the app can stop the work on it. Someone who
/// presses stop here has to know that.
struct InApp<'a> {
    hub: &'a Arc<Hub>,
    room: &'a str,
    app: &'a str,
    goes_on: bool,
}

impl<'a> InApp<'a> {
    fn new(slow: &Slow<'a>, goes_on: bool) -> Self {
        InApp {
            hub: slow.hub,
            room: slow.room,
            app: slow.app,
            goes_on,
        }
    }
}

impl Drop for InApp<'_> {
    fn drop(&mut self) {
        if self.goes_on && self.hub.chat(self.room).is_some() {
            let text = format!(
                "The {} app already has this message and goes on with it. To stop that, press stop there.",
                self.app
            );
            self.hub.notice(self.room, text, None);
        }
    }
}

/// Leaves a message in a chat that Claude Code has open, and waits for the
/// answer. Nothing when the chat was closed before the message was in it.
async fn claude_app(
    config: &AgentConfig,
    id: &str,
    open: past::Running,
    text: &str,
    slow: &mut Slow<'_>,
    on_text: &mut impl FnMut(&str),
) -> Result<Option<String>> {
    let address = open
        .messaging_socket_path
        .as_deref()
        .context("this chat is open in a Claude Code that is too old to take messages; update it, or close the chat there")?;
    let mut watch = Watch::new(id)?;
    let number = claude::leave_message(config, address, text).await?;
    past::remember_sent(&number);
    watch.look_for(number);
    let mut in_app = InApp::new(slow, true);
    let outcome = claude_answer(id, open.pid, &mut watch, slow, on_text).await;
    in_app.goes_on = false;
    outcome
}

async fn claude_answer(
    id: &str,
    pid: u32,
    watch: &mut Watch,
    slow: &mut Slow<'_>,
    on_text: &mut impl FnMut(&str),
) -> Result<Option<String>> {
    let mut shown = 0;
    let (mut quiet, mut gone) = (0, 0);
    loop {
        tokio::time::sleep(LOOK).await;
        let news = watch.update()?;
        for text in watch.pieces().iter().skip(shown) {
            on_text(if shown > 0 { "\n\n" } else { "" });
            on_text(text);
            shown += 1;
        }
        let state = past::running(id).into_iter().find(|r| r.pid == pid);
        gone = if state.is_none() { gone + 1 } else { 0 };
        let idle = state.is_some_and(|state| state.is_idle());
        // Between two steps of its work it can look idle for a moment.
        quiet = if idle && !news { quiet + 1 } else { 0 };
        let done = quiet > 2 || gone > 2 || watch.over;
        if done && let Some(why) = &watch.failed {
            bail!("{}", super::shorten(why, 400));
        }
        if done && let Some(said) = watch.said() {
            return Ok(Some(said));
        }
        if watch.over {
            bail!("it was stopped in the app before it answered");
        }
        if gone > 2 {
            if watch.arrived {
                bail!("the chat was closed in its app before it answered");
            }
            return Ok(None);
        }
        if watch.arrived {
            // Right after a message arrives, it still looks idle.
            if quiet > 12 {
                bail!("it was stopped in the app before it answered");
            }
        } else if quiet == 0 {
            // It is busy, and takes the message when it is done.
            slow.since = Instant::now();
        } else {
            slow.check(|app| {
                format!(
                    "{app} has the message, but keeps it back until you allow it. Open this chat in the {app} app to let it through."
                )
            });
            if slow.since.elapsed() > HELD {
                bail!("the message was not let into the chat in the app");
            }
        }
    }
}

/// Puts a message in the queue of a chat that the ChatGPT app has open, and
/// waits until the app has answered it. Nothing when the chat was closed before
/// the app took the message.
async fn chatgpt_app(
    config: &AgentConfig,
    id: &str,
    text: &str,
    slow: &mut Slow<'_>,
) -> Result<Option<String>> {
    let mut queued = chatgpt::Queued::add(config, id, text).await?;
    let mut in_app = InApp::new(slow, false);
    let outcome = chatgpt_answer(id, &mut queued, &mut in_app, slow).await;
    in_app.goes_on = false;
    outcome
}

async fn chatgpt_answer(
    id: &str,
    queued: &mut chatgpt::Queued,
    in_app: &mut InApp<'_>,
    slow: &mut Slow<'_>,
) -> Result<Option<String>> {
    let mut gone = 0;
    loop {
        tokio::time::sleep(LOOK).await;
        // Before the look, so that an answer that was finished just before the
        // app was closed is still found.
        let open = chatgpt::is_open(id) != Some(false);
        gone = if open { 0 } else { gone + 1 };
        if let Some(answer) = queued.look().await? {
            return Ok(Some(answer));
        }
        in_app.goes_on = queued.taken;
        if gone > 2 {
            if queued.taken {
                bail!("the chat was closed in its app before it answered");
            }
            // Otherwise it was taken or removed a moment ago, and the next looks
            // will show which.
            if queued.withdraw().await? {
                return Ok(None);
            }
        }
        if !queued.taken {
            slow.check(|app| {
                format!(
                    "The message is waiting in this chat's queue in the {app} app. It goes on when the work there is done. If you stopped the last answer there, open the chat and send the message on."
                )
            });
        }
    }
}
