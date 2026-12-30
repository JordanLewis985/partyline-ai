//! Any server that speaks the OpenAI chat completions format.

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde_json::{Value, json};

use super::shorten;
use crate::config::AgentConfig;
use crate::keys;

const MAX_OTHER: usize = 4_000_000;

pub struct Openai {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    model: String,
    messages: Vec<Value>,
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
    pub fn open(id: &str, config: &AgentConfig, system: String) -> Result<Self> {
        let base = config
            .base_url
            .as_deref()
            .context("it has no address set")?;
        let model = config.model.clone().context("it has no model set")?;
        Ok(Self::new(base, key_of(id, config)?, model, system))
    }

    pub fn new(base: &str, key: Option<String>, model: String, system: String) -> Self {
        Openai {
            http: client(base),
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            key,
            model,
            messages: vec![json!({ "role": "system", "content": system })],
        }
    }

    /// Whether its key is still the one to use.
    pub fn has_key_of(&self, id: &str, config: &AgentConfig) -> bool {
        key_of(id, config).is_ok_and(|key| key == self.key)
    }

    pub async fn turn(&mut self, prompt: &str, mut on_text: impl FnMut(&str)) -> Result<String> {
        self.messages
            .push(json!({ "role": "user", "content": prompt }));
        let mut request = self.http.post(&self.url).json(&json!({
            "model": self.model,
            "messages": self.messages,
            "stream": true,
        }));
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
        let mut answer = String::new();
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
                let content = &event["choices"][0]["delta"]["content"];
                // Some send their thoughts and the answer as a list of pieces.
                let pieces = content.as_array().into_iter().flatten();
                let pieces = pieces.filter_map(|piece| piece["text"].as_str());
                for text in content.as_str().into_iter().chain(pieces) {
                    answer.push_str(text);
                    if !answer.trim_start().starts_with('{') {
                        on_text(text);
                    }
                }
            }
        }
        other.push_str(&String::from_utf8_lossy(&buffer));
        if answer.is_empty()
            && let Ok(whole) = serde_json::from_str::<Value>(other.trim())
        {
            match whole["choices"][0]["message"]["content"].as_str() {
                Some(text) => answer = text.into(),
                None => bail!("{}", reason(&other)),
            }
        }
        let answer = only_text(answer);
        self.messages
            .push(json!({ "role": "assistant", "content": answer }));
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::{only_text, reason};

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
