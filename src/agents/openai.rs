//! Any server that speaks the OpenAI chat completions format.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde_json::{Map, Value, json};

use super::shorten;
use crate::config::AgentConfig;
use crate::hub::{Chat, Hub};
use crate::ops::{self, Op};
use crate::{keys, mcp};

const MAX_OTHER: usize = 4_000_000;
/// How often it may use its tools for one answer.
const MAX_ROUNDS: usize = 12;

pub struct Openai {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    model: String,
    messages: Vec<Value>,
    reach: Option<Reach>,
}

/// What the AI in a chat needs to talk to the other chats.
pub struct Reach {
    pub hub: Arc<Hub>,
    pub chat: Chat,
    /// What it is told instead when its model cannot use tools.
    pub without: String,
}

/// What came back for one request.
#[derive(Default)]
struct Reply {
    text: String,
    /// The tools it wants to use, just as it wrote them.
    calls: Vec<Value>,
    /// What some services want to see again together with those.
    extra: Map<String, Value>,
}

impl Reply {
    /// Adds a piece of a streamed answer, or a whole one.
    fn add(&mut self, piece: &Value, on_text: &mut impl FnMut(&str)) {
        let content = &piece["content"];
        // Some send their thoughts and the answer as a list of pieces.
        let pieces = content.as_array().into_iter().flatten();
        let pieces = pieces.filter_map(|piece| piece["text"].as_str());
        for text in content.as_str().into_iter().chain(pieces) {
            self.text.push_str(text);
            if !self.text.trim_start().starts_with('{') {
                on_text(text);
            }
        }
        for call in piece["tool_calls"].as_array().into_iter().flatten() {
            self.add_call(call);
        }
        if let Some(text) = piece["reasoning_content"].as_str() {
            let all = self.extra.entry("reasoning_content").or_insert(json!(""));
            *all = json!(format!("{}{text}", all.as_str().unwrap_or_default()));
        }
        if let Some(more) = piece["reasoning_details"].as_array() {
            let all = self.extra.entry("reasoning_details").or_insert(json!([]));
            let all = all.as_array_mut().expect("made above");
            for piece in more {
                if !all.last_mut().is_some_and(|last| continues(last, piece)) {
                    all.push(piece.clone());
                }
            }
        }
    }

    /// The arguments come in pieces, the rest comes once.
    fn add_call(&mut self, piece: &Value) {
        let known = self.calls.iter().position(|call| {
            let same = |key: &str| !piece[key].is_null() && piece[key] == call[key];
            match piece["index"].is_null() {
                true => same("id"),
                // Some give every call the same number.
                false => {
                    same("index") && (piece["id"].is_null() || piece["id"] == "" || same("id"))
                }
            }
        });
        let Some(at) = known else {
            self.calls.push(piece.clone());
            return;
        };
        let call = &mut self.calls[at];
        if let Some(more) = piece["function"]["arguments"].as_str() {
            let old = call["function"]["arguments"].as_str().unwrap_or_default();
            call["function"]["arguments"] = json!(format!("{old}{more}"));
        }
        for (key, value) in piece.as_object().into_iter().flatten() {
            if key != "function" && !value.is_null() && value != "" {
                call[key.as_str()] = value.clone();
            }
        }
    }
}

/// Adds a piece of a thought to the one before it, when it belongs to that. A
/// service wants its thoughts back whole.
fn continues(last: &mut Value, piece: &Value) -> bool {
    let text = match piece["type"].as_str() {
        Some("reasoning.text") if last["signature"].as_str().is_none_or(str::is_empty) => "text",
        Some("reasoning.summary") => "summary",
        _ => return false,
    };
    if last["type"] != piece["type"] {
        return false;
    }
    let old = last[text].as_str().unwrap_or_default();
    let more = piece[text].as_str().unwrap_or_default();
    last[text] = json!(format!("{old}{more}"));
    for key in ["signature", "format"] {
        if !piece[key].is_null() {
            last[key] = piece[key].clone();
        }
    }
    true
}

/// Whether the model cannot use tools. It is worth asking without them then.
/// A complaint about one bad call is something else.
fn is_about_tools(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Refused>().is_some_and(|r| {
        let text = r.text.to_lowercase();
        let cannot = ["support", "requir", "enable", "unknown", "unrecognized"];
        (text.contains("tool") || text.contains("function call"))
            && cannot.iter().any(|word| text.contains(word))
    })
}

/// A call the way it goes back to the server. Some refuse what they wrote
/// themselves when it is not whole.
fn tidy_call(call: &Value, number: usize) -> Value {
    let mut call = call.clone();
    if let Some(fields) = call.as_object_mut() {
        fields.remove("index");
    }
    call["type"] = json!("function");
    if call["id"].as_str().is_none_or(str::is_empty) {
        call["id"] = json!(format!("call_{number}"));
    }
    let given = &call["function"]["arguments"];
    let whole = given.is_object()
        || given
            .as_str()
            .is_some_and(|text| serde_json::from_str::<Map<String, Value>>(text).is_ok());
    if !whole {
        call["function"]["arguments"] = json!("{}");
    }
    call
}

/// What a server answered instead of doing it.
#[derive(Debug)]
pub struct Refused {
    pub status: reqwest::StatusCode,
    pub text: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.text.as_str() {
            "" => write!(f, "the server said {}", self.status),
            text => write!(f, "the server said: {text}"),
        }
    }
}

impl std::error::Error for Refused {}

/// Small models sometimes answer in the form in which they get the messages.
fn only_text(answer: String) -> String {
    match serde_json::from_str::<Value>(answer.trim()) {
        Ok(copied) if copied["from"].is_string() => match copied["text"].as_str() {
            Some(text) => text.into(),
            None => answer,
        },
        _ => answer,
    }
}

/// The reason in an answer. Every service puts it somewhere else.
fn reason(body: &str) -> String {
    let Ok(answer) = serde_json::from_str::<Value>(body) else {
        // Probably a web page.
        return match body.trim_start().starts_with('<') {
            true => String::new(),
            false => shorten(body.trim(), 300),
        };
    };
    let answer = answer.get(0).unwrap_or(&answer);
    let places = [
        &answer["error"]["message"],
        &answer["error"],
        &answer["message"],
        &answer["detail"],
        &answer["detail"][0]["msg"],
    ];
    let text = places.iter().find_map(|place| place.as_str());
    shorten(text.unwrap_or(body).trim(), 300)
}

/// Only lets an answer through that went well.
pub async fn went_well(answer: reqwest::Response) -> Result<reqwest::Response> {
    let status = answer.status();
    if status.is_success() {
        return Ok(answer);
    }
    let text = reason(&answer.text().await.unwrap_or_default());
    Err(Refused { status, text }.into())
}

/// What stays on this computer must not go through a company's proxy.
pub fn client(base: &str) -> reqwest::Client {
    match crate::add::is_here(base) {
        true => reqwest::Client::builder().no_proxy().build(),
        false => reqwest::Client::builder().build(),
    }
    .expect("the settings above are fine")
}

/// An AI's key: from the environment, or the one that was pasted in the window.
pub fn key_of(id: &str, config: &AgentConfig) -> Result<Option<String>> {
    match config.api_key_env.as_deref() {
        Some(name) => Ok(Some(std::env::var(name).with_context(|| {
            format!("the environment variable {name}, which should hold its key, is not set")
        })?)),
        None => keys::get(id),
    }
}

impl Openai {
    pub fn open(
        id: &str,
        config: &AgentConfig,
        system: String,
        reach: Option<Reach>,
    ) -> Result<Self> {
        let base = config
            .base_url
            .as_deref()
            .context("it has no address set")?;
        let model = config.model.clone().context("it has no model set")?;
        let mut ai = Self::new(base, key_of(id, config)?, model, system);
        ai.reach = reach;
        Ok(ai)
    }

    pub fn new(base: &str, key: Option<String>, model: String, system: String) -> Self {
        Openai {
            http: client(base),
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            key,
            model,
            messages: vec![json!({ "role": "system", "content": system })],
            reach: None,
        }
    }

    /// Whether its key is still the one to use.
    pub fn has_key_of(&self, id: &str, config: &AgentConfig) -> bool {
        key_of(id, config).is_ok_and(|key| key == self.key)
    }

    pub async fn turn(&mut self, prompt: &str, mut on_text: impl FnMut(&str)) -> Result<String> {
        self.messages
            .push(json!({ "role": "user", "content": prompt }));
        let mut answer = String::new();
        for round in 1..=MAX_ROUNDS {
            // In the end it has to make do with what it has.
            let with_tools = round < MAX_ROUNDS;
            let reply = match self.ask(with_tools, &mut on_text).await {
                Err(e) if self.reach.is_some() && is_about_tools(&e) => {
                    let reach = self.reach.take().expect("looked just now");
                    self.messages[0]["content"] = json!(reach.without);
                    self.ask(false, &mut on_text).await?
                }
                reply => reply?,
            };
            let text = only_text(reply.text);
            if !answer.is_empty() && !text.is_empty() {
                answer.push_str("\n\n");
            }
            answer.push_str(&text);
            // Announcing that it will ask someone is not an answer yet.
            let ends_empty = text.trim().is_empty();
            let mut message = json!({ "role": "assistant", "content": text });
            for (key, value) in reply.extra {
                message[key] = value;
            }
            let reach = self.reach.as_ref().filter(|_| with_tools);
            let (Some(reach), false) = (reach, reply.calls.is_empty()) else {
                self.messages.push(message);
                return Ok(if ends_empty { String::new() } else { answer });
            };
            let calls = reply.calls.iter().enumerate();
            let calls: Vec<Value> = calls.map(|(i, call)| tidy_call(call, i)).collect();
            message["tool_calls"] = json!(calls);
            self.messages.push(message);
            for call in &calls {
                let result = use_tool(reach, &call["function"]).await;
                let result = result.unwrap_or_else(|e| format!("That did not work: {e:#}"));
                self.messages
                    .push(json!({ "role": "tool", "tool_call_id": call["id"], "content": result }));
            }
            if !answer.is_empty() {
                on_text("\n\n");
            }
        }
        unreachable!("the last round always ends it")
    }

    /// One request with everything that was said so far.
    async fn ask(&self, with_tools: bool, on_text: &mut impl FnMut(&str)) -> Result<Reply> {
        let mut body = json!({
            "model": self.model,
            "messages": self.messages,
            "stream": true,
        });
        if with_tools && self.reach.is_some() {
            body["tools"] = json!(mcp::chat_tools());
        }
        let mut request = self.http.post(&self.url).json(&body);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("could not reach {}", self.url))?;
        let response = went_well(response).await?;
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut reply = Reply::default();
        // Some servers send no stream, whatever they are asked.
        let mut other = String::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk?);
            while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim().strip_prefix("data:") else {
                    if other.len() < MAX_OTHER {
                        other.push_str(&line);
                    }
                    continue;
                };
                let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                if !event["error"].is_null() {
                    bail!("{}", reason(data));
                }
                reply.add(&event["choices"][0]["delta"], on_text);
            }
        }
        other.push_str(&String::from_utf8_lossy(&buffer));
        if reply.text.is_empty()
            && reply.calls.is_empty()
            && let Ok(whole) = serde_json::from_str::<Value>(other.trim())
        {
            let message = &whole["choices"][0]["message"];
            if message.is_null() {
                bail!("{}", reason(&other));
            }
            reply.add(message, on_text);
        }
        Ok(reply)
    }
}

/// Does what the AI asked for, in the way it works for the AI in any chat.
async fn use_tool(reach: &Reach, function: &Value) -> Result<String> {
    let given = &function["arguments"];
    let given = match given.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => given.clone(),
    };
    let text = |name: &str| {
        let value = given[name].as_str().map(str::to_string);
        value.with_context(|| format!("\"{name}\" is missing"))
    };
    let op = match function["name"].as_str().unwrap_or_default() {
        "list_chats" => Op::Chats,
        "message_chat" => Op::MessageChat {
            chat: text("chat")?,
            text: text("message")?,
        },
        other => bail!("there is no tool called \"{other}\""),
    };
    let result = ops::run_in_chat(&reach.hub, &reach.chat, op).await?;
    Ok(result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thoughts_go_back_in_one_piece() {
        let mut reply = Reply::default();
        for piece in [
            json!({ "type": "reasoning.text", "text": "a", "index": 0 }),
            json!({ "type": "reasoning.text", "text": "b", "index": 0 }),
            json!({ "type": "reasoning.text", "signature": "s", "index": 0 }),
            json!({ "type": "reasoning.text", "text": "c", "index": 0 }),
            json!({ "type": "reasoning.encrypted", "data": "x" }),
            json!({ "type": "reasoning.encrypted", "data": "y" }),
        ] {
            reply.add(&json!({ "reasoning_details": [piece] }), &mut |_| {});
        }
        let all = reply.extra["reasoning_details"].as_array().unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0]["text"], "ab");
        assert_eq!(all[0]["signature"], "s");
    }

    #[test]
    fn a_broken_call_goes_back_whole() {
        let tidy = |given: Value| {
            tidy_call(
                &json!({ "index": 0, "function": { "name": "x", "arguments": given } }),
                3,
            )
        };
        assert_eq!(tidy(json!("{\"a\":"))["function"]["arguments"], "{}");
        assert_eq!(tidy(json!(""))["function"]["arguments"], "{}");
        assert_eq!(
            tidy(json!("{\"a\":1}"))["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(tidy(json!("{}"))["id"], "call_3");
    }

    #[test]
    fn only_a_model_without_tools_loses_them() {
        let said = |text: &str| {
            is_about_tools(&anyhow::Error::new(Refused {
                status: reqwest::StatusCode::BAD_REQUEST,
                text: text.into(),
            }))
        };
        assert!(said("gemma3 does not support tools"));
        assert!(said("No endpoints found that support tool use"));
        assert!(!said("Failed to parse tool call arguments as JSON"));
    }

    #[test]
    fn a_tool_call_is_put_together_from_its_pieces() {
        let mut reply = Reply::default();
        for piece in [
            json!({ "tool_calls": [{ "index": 0, "id": "a", "function": { "name": "message_chat", "arguments": "" }, "extra_content": { "google": 1 } }] }),
            json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "{\"chat\":" } }] }),
            json!({ "tool_calls": [{ "index": 0, "id": "", "function": { "arguments": "\"x\"}" } }] }),
            // Ollama and Gemini may number them all the same.
            json!({ "tool_calls": [{ "index": 0, "id": "b", "function": { "name": "list_chats", "arguments": "{}" } }] }),
            json!({ "reasoning_content": "h" }),
            json!({ "reasoning_content": "m", "content": null }),
        ] {
            reply.add(&piece, &mut |_| {});
        }
        assert_eq!(reply.calls.len(), 2);
        assert_eq!(reply.calls[0]["function"]["arguments"], r#"{"chat":"x"}"#);
        assert_eq!(reply.calls[0]["extra_content"]["google"], 1);
        assert_eq!(reply.calls[1]["id"], "b");
        assert_eq!(reply.extra["reasoning_content"], "hm");
        assert_eq!(reply.text, "");
    }

    #[test]
    fn a_copied_form_is_taken_off() {
        let text = |answer: &str| only_text(answer.into());
        assert_eq!(text(r#"{"from":"Qwen","is":"ai","text":"42"}"#), "42");
        for normal in ["42", r#"{"text":"42"}"#, r#"Here: {"from":"a","text":"b"}"#] {
            assert_eq!(text(normal), normal);
        }
    }

    #[test]
    fn the_reason_is_found_wherever_it_is() {
        for body in [
            r#"{"error":{"message":"no","code":401}}"#,
            r#"[{"error":{"code":400,"message":"no"}}]"#,
            r#"{"code":"invalid-argument","error":"no"}"#,
            r#"{"detail":"no"}"#,
            "no",
        ] {
            assert_eq!(reason(body), "no");
        }
        assert_eq!(reason("<html>big page</html>"), "");
        assert_eq!(reason(r#"{"else":1}"#), r#"{"else":1}"#);
    }
}
