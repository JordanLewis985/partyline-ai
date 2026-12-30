//! Any server that speaks the OpenAI chat completions format.

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde_json::{Value, json};

use super::shorten;
use crate::config::AgentConfig;

pub struct Openai {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    model: String,
    messages: Vec<Value>,
}

impl Openai {
    pub fn open(config: &AgentConfig, system: String) -> Result<Self> {
        let base = config
            .base_url
            .as_deref()
            .context("it has no address set")?;
        let key = match config.api_key_env.as_deref() {
            Some(name) => Some(std::env::var(name).with_context(|| {
                format!("the environment variable {name}, which should hold its key, is not set")
            })?),
            None => None,
        };
        Ok(Openai {
            http: reqwest::Client::new(),
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            key,
            model: config.model.clone().context("it has no model set")?,
            messages: vec![json!({ "role": "system", "content": system })],
        })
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
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("the server said {status}: {}", shorten(&body, 300));
        }
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut answer = String::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk?);
            while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                if let Some(message) = event["error"]["message"].as_str() {
                    bail!("{}", shorten(message, 300));
                }
                if let Some(text) = event["choices"][0]["delta"]["content"].as_str() {
                    answer.push_str(text);
                    on_text(text);
                }
            }
        }
        self.messages
            .push(json!({ "role": "assistant", "content": answer }));
        Ok(answer)
    }
}
