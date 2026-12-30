//! Adding an AI with as little work for the person as possible: programs on
//! this computer are found by looking, and a service needs only a key.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use tokio::time::error::Elapsed;

use crate::agents::openai::{self, Openai, Refused, went_well};
use crate::config::{self, AgentConfig, AgentKind, Config};
use crate::hub::{Hub, clean_name};
use crate::{keys, process};

/// A service that needs a key.
struct Service {
    id: &'static str,
    name: &'static str,
    about: &'static str,
    base_url: &'static str,
    /// Where the person makes a key.
    key_page: &'static str,
    /// Good models to talk to, the best one first.
    models: &'static [&'static str],
}

const SERVICES: &[Service] = &[
    Service {
        id: "gemini",
        name: "Gemini",
        about: "By Google. Some models are free, and then Google may use what you write.",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        key_page: "https://aistudio.google.com/apikey",
        models: &["gemini-helium", "gemini-3.8-flash", "gemini-3.5-flash-lite"],
    },
    Service {
        id: "grok",
        name: "Grok",
        about: "By xAI. You pay xAI for what you use, also if you have a Grok subscription.",
        base_url: "https://api.grok.com/v1",
        key_page: "https://console.x.ai/team/default/api-keys",
        models: &["grok-4.7", "grok-4.3"],
    },
    Service {
        id: "openrouter",
        name: "OpenRouter",
        about: "Hundreds of AIs in one place, some of them free. You only sign in.",
        base_url: "https://openrouter.ai/api/v1",
        key_page: "https://openrouter.ai/settings/keys",
        models: &["openrouter/free"],
    },
    Service {
        id: "deepseek",
        name: "DeepSeek",
        about: "You pay DeepSeek for what you use.",
        base_url: "https://api.deepseek.com",
        key_page: "https://platform.deepseek.com/api_keys",
        models: &["deepseek-flash", "deepseek-v4-pro"],
    },
    Service {
        id: "mistral",
        name: "Mistral",
        about: "You pay Mistral for what you use.",
        base_url: "https://api.mistral.ai/v1",
        key_page: "https://console.mistral.ai/api-keys",
        models: &["mistral-small-latest", "mistral-large-latest"],
    },
];

/// Programs that run AIs on this computer, and where they answer.
const PROGRAMS: &[(&str, u16)] = &[
    ("Ollama", 11434),
    ("LM Studio", 1234),
    ("Jan", 1337),
    ("llama.cpp", 9931),
    ("KoboldCpp", 5001),
];

const LOOK: Duration = Duration::from_millis(1500);
const LIST: Duration = Duration::from_secs(20);
const TRY: Duration = Duration::from_secs(60);
const MAX_KEY: usize = 1000;
const MAX_MODEL: usize = 200;

#[derive(Debug, PartialEq, Serialize)]
struct Model {
    id: String,
    name: String,
    /// In bytes, when the program says so.
    size: Option<u64>,
    /// Some models of a program on this computer run at a company after all.
    cloud: bool,
}

/// "qwen/qwen3-8b" and "qwen3:8b" are both Qwen3 8b to a person.
fn nice_name(model: &str) -> String {
    let short = model.rsplit(['/', '\\']).next().unwrap_or(model);
    let short = short.strip_suffix(":latest").unwrap_or(short);
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let name: String = short
        .chars()
        .map(|c| if allowed(c) { c } else { ' ' })
        .take(32)
        .collect();
    let name = name.trim();
    let mut letters = name.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => "AI".into(),
    }
}

/// The models in an answer. The ones that cannot chat are left out, as far as
/// that can be seen.
fn models_in(answer: &Value) -> Vec<Model> {
    let list = answer.as_array();
    let list = list.or(answer["data"].as_array());
    let list = list.or(answer["models"].as_array());
    let name_of = |m: &Value| -> Option<String> {
        let names = [&m["id"], &m["key"], &m["name"]];
        let name = names.iter().find_map(|name| name.as_str())?;
        Some(name.strip_prefix("models/").unwrap_or(name).into())
    };
    let chats = |m: &&Value| {
        let name = name_of(m).unwrap_or_default().to_lowercase();
        let has = |list: &Value, what: &str| match list.as_array() {
            Some(list) if !list.is_empty() => list.iter().any(|one| one == what),
            _ => true,
        };
        let writes_only = match m["architecture"]["output_modalities"].as_array() {
            Some(kinds) => kinds.iter().all(|kind| kind == "text"),
            None => true,
        };
        !matches!(
            m["type"].as_str(),
            Some("embeddings" | "embedding" | "decision")
        ) && has(&m["capabilities"], "completion")
            && m["capabilities"]["completion_chat"] != false
            && has(&m["endpoints"], "/api/v1/chat/completions")
            && writes_only
            && ![
                "embed", "rerank", "whisper", "-tts", "-image", "imagine", "voice",
            ]
            .iter()
            .any(|other| name.contains(other))
    };
    let found = list.into_iter().flatten().filter(chats).filter_map(|m| {
        let id = name_of(m)?;
        Some(Model {
            name: nice_name(&id),
            id,
            size: m["size"].as_u64(),
            cloud: m["remote_host"].is_string(),
        })
    });
    found.collect()
}

fn local_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

/// Which AI programs answer on this computer, and what models they have.
async fn programs() -> Vec<Value> {
    let http = process::http();
    let looks = PROGRAMS.iter().map(|(name, port)| {
        let http = &http;
        async move {
            // The first one that answers says the most about the models.
            for path in ["api/tags", "api/v0/models", "v1/models"] {
                let address = format!("http://127.0.0.1:{port}/{path}");
                let Ok(answer) = http.get(address).timeout(LOOK).send().await else {
                    return None;
                };
                if !answer.status().is_success() {
                    continue;
                }
                let Ok(answer) = answer.json::<Value>().await else {
                    continue;
                };
                if answer["data"].is_array() || answer["models"].is_array() {
                    return Some(json!({
                        "program": name,
                        "base_url": local_url(*port),
                        "models": models_in(&answer),
                    }));
                }
            }
            None
        }
    });
    let found = futures::future::join_all(looks).await;
    found.into_iter().flatten().collect()
}

/// Everything the window needs to offer.
pub async fn offers(config: &Config) -> Value {
    let id_of = |base_url: &str, model: Option<&str>| {
        let same = |a: &AgentConfig| {
            is_at(a, base_url) && model.is_none_or(|m| a.model.as_deref() == Some(m))
        };
        let found = config.agents.iter().filter(|(_, a)| same(a));
        found.max_by_key(|(_, a)| a.enabled).map(|(id, _)| id)
    };
    let mut programs = programs().await;
    for program in &mut programs {
        let base_url = program["base_url"].as_str().unwrap_or_default().to_string();
        for model in program["models"].as_array_mut().into_iter().flatten() {
            let added = id_of(&base_url, model["id"].as_str());
            model["added"] = json!(added);
        }
    }
    let services: Vec<Value> = SERVICES
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "about": s.about,
                "key_page": s.key_page,
                "added": id_of(s.base_url, None),
            })
        })
        .collect();
    json!({ "programs": programs, "services": services })
}

#[derive(Deserialize)]
pub struct Wanted {
    /// One of the services that are known here.
    service: Option<String>,
    /// Where any other AI answers.
    base_url: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    key: String,
}

/// The same address, written in one way.
fn tidy_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix("/chat/completions").unwrap_or(url);
    url.replace("//localhost:", "//127.0.0.1:")
}

fn is_at(agent: &AgentConfig, base_url: &str) -> bool {
    agent.base_url.as_deref().map(tidy_url) == Some(tidy_url(base_url))
}

/// Whether an address stays on this computer.
pub fn is_here(url: &str) -> bool {
    let url = reqwest::Url::parse(url).ok();
    let host = url.as_ref().and_then(|u| u.host_str()).unwrap_or_default();
    let ip = host.trim_matches(['[', ']']).parse::<IpAddr>();
    host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
}

/// Whether an address stays at home, where nothing is encrypted.
fn is_near(url: &str) -> bool {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or_default();
    let near = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        // The second one is what Tailscale uses.
        Ok(IpAddr::V4(ip)) => {
            ip.is_private() || ip.is_link_local() || {
                let [a, b, ..] = ip.octets();
                a == 100 && (64..128).contains(&b)
            }
        }
        Ok(IpAddr::V6(ip)) => ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => !host.contains('.') || host.ends_with(".local"),
    };
    near || is_here(url)
}

fn check_url(url: &str) -> Result<String> {
    let mut url = tidy_url(url);
    if url.is_empty() {
        bail!("write the address first");
    }
    if !url.contains("://") {
        let plain = format!("http://{url}");
        url = match is_near(&plain) {
            true => tidy_url(&plain),
            false => format!("https://{url}"),
        };
    }
    let parsed = reqwest::Url::parse(&url).ok();
    let parsed = parsed.filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
    let parsed = parsed.context("that is not an address. It looks like https://example.com/v1")?;
    if parsed.scheme() == "http" && !is_near(&url) {
        bail!("this address is not encrypted, so others could read along. Use https://");
    }
    Ok(match parsed.path() {
        // Nearly every one of them answers there.
        "/" | "" => format!("{url}/v1"),
        _ => url,
    })
}

/// People copy a key with a space, a line end or quotes around it.
fn check_key(key: &str) -> Result<Option<&str>> {
    let key = key.trim().trim_matches(['"', '\'', '`']).trim();
    if key.is_empty() {
        return Ok(None);
    }
    if key.len() > MAX_KEY || !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("that is not a key: a key is one piece of text without spaces");
    }
    Ok(Some(key))
}

pub fn check_model(model: &str) -> Result<()> {
    if model.len() > MAX_MODEL || model.chars().any(char::is_control) {
        bail!("that does not look like a model name");
    }
    Ok(())
}

/// Whether the server turned the key down. They do not agree on how to say it.
fn is_about_key(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Refused>().is_some_and(|r| {
        let text = r.text.to_lowercase();
        let named = ["api key", "api_key", "apikey", "auth key", "unauthorized"];
        r.status == StatusCode::UNAUTHORIZED
            || matches!(r.status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN)
                && named.iter().any(|word| text.contains(word))
    })
}

/// Whether the key is fine but there is nothing to pay with.
fn is_about_credit(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Refused>().is_some_and(|r| {
        let text = r.text.to_lowercase();
        r.status == StatusCode::PAYMENT_REQUIRED
            || r.status == StatusCode::FORBIDDEN && text.contains("credits")
    })
}

/// Whether it may work in a minute. The key is fine then.
fn is_passing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Elapsed>().is_some()
        || e.downcast_ref::<Refused>().is_some_and(|r| {
            r.status == StatusCode::TOO_MANY_REQUESTS || r.status.is_server_error()
        })
}

async fn list(base_url: &str, key: Option<&str>) -> Result<Vec<Model>> {
    let mut request = openai::client(base_url)
        .get(format!("{base_url}/models"))
        .timeout(LIST);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let answer = request.send().await;
    let answer = answer.map_err(|_| anyhow!("nothing answers at {base_url}"))?;
    let answer = went_well(answer).await?.json::<Value>().await;
    let answer = answer.context("it does not answer the way an AI server does")?;
    Ok(models_in(&answer))
}

/// Has the AI say something. That is the only sure sign that it will work.
async fn try_out(base_url: &str, key: Option<&str>, model: &str) -> Result<()> {
    let system = "This is a short test.".to_string();
    let mut ai = Openai::new(base_url, key.map(str::to_string), model.into(), system);
    let answer = tokio::time::timeout(TRY, ai.turn("Say ok.", |_| {})).await;
    answer.context("it did not answer within a minute")??;
    Ok(())
}

/// Two with the same name could not be told apart.
fn free_label(config: &Config, label: &str) -> String {
    let taken = |label: &str| {
        let label = label.to_lowercase();
        let mut others = config.agents.values().map(|a| a.label.to_lowercase());
        label == config.human_name.to_lowercase() || others.any(|other| other == label)
    };
    let short: String = label.chars().take(28).collect();
    let numbered = (2..).map(|n| format!("{} {n}", short.trim_end()));
    let mut names = std::iter::once(label.to_string()).chain(numbered);
    let free = names.find(|name| !taken(name));
    free.expect("there is always a next number")
}

/// A name for `@` that nobody has yet.
fn free_id(config: &Config, name: &str, base_url: &str) -> String {
    let letters = name.to_lowercase();
    let letters = letters.chars().map(|c| match c {
        c if c.is_ascii_alphanumeric() => c,
        _ => '-',
    });
    let words: String = letters.collect();
    let words: Vec<&str> = words.split('-').filter(|w| !w.is_empty()).collect();
    let id = match words.join("-") {
        id if id.is_empty() => "ai".into(),
        id => id,
    };
    let human = config.human_name.to_lowercase();
    let taken = |id: &str| {
        config.agents.contains_key(id)
            // Its old chats are not for an AI from somewhere else.
            || config.removed.get(id).is_some_and(|url| url != base_url)
            || id == human
            || ["human", "partyline", "claude", "chatgpt", "codex", "main"].contains(&id)
            || id.ends_with("-app")
            || id.starts_with("claude-code")
    };
    if !taken(&id) {
        return id;
    }
    let ids = (2..).map(|n| format!("{id}-{n}"));
    ids.into_iter()
        .find(|id| !taken(id))
        .expect("there is always a next number")
}

/// Adds an AI once it is clear that it works. When only the person can say
/// which model it should be, the answer is the list to choose from.
pub async fn add(hub: &Hub, wanted: Wanted) -> Result<Value> {
    let service = match &wanted.service {
        Some(id) => {
            let known = SERVICES.iter().find(|s| s.id == id);
            Some(known.context("that service is not known")?)
        }
        None => None,
    };
    let base_url = match service {
        Some(service) => service.base_url.to_string(),
        None => check_url(wanted.base_url.as_deref().unwrap_or_default())?,
    };
    let key = check_key(&wanted.key)?;
    let model = wanted.model.trim();
    check_model(model)?;
    // Another model of an AI that is here already goes with the same key.
    let config = hub.config();
    let mut here = config.agents.iter().filter(|(_, a)| is_at(a, &base_url));
    let saved = match (key, here.next()) {
        (None, Some((id, agent))) => openai::key_of(id, agent)?,
        _ => None,
    };
    let from_env = match &saved {
        Some(_) => config.agents.values().find(|a| is_at(a, &base_url)),
        None => None,
    };
    let from_env = from_env.and_then(|a| a.api_key_env.clone());
    let key = key.or(saved.as_deref());
    if service.is_some() && key.is_none() {
        bail!("paste your key first");
    }
    let refused = |e: anyhow::Error| match (is_about_key(&e), key) {
        (true, Some(_)) if service.is_some_and(|s| s.id == "gemini") => anyhow!(
            "this key was not accepted. Copy it again, from start to end. A key that you just made can take a minute to start working"
        ),
        (true, Some(_)) => anyhow!("this key was not accepted. Copy it again, from start to end"),
        (true, None) => anyhow!("this one needs a key"),
        _ => e,
    };

    let mut found = list(&base_url, key).await;
    if found.as_ref().is_err_and(is_about_key) {
        return Err(refused(found.unwrap_err()));
    }
    // One that does not answer at all will not chat either.
    if let Err(e) = &found
        && e.downcast_ref::<Refused>().is_none()
        && service.is_none()
    {
        bail!("{e:#}");
    }
    let has = |id: &str| match &found {
        Ok(found) if !found.is_empty() => found.iter().any(|m| m.id == id),
        _ => true,
    };
    let candidates: Vec<String> = match service {
        _ if !model.is_empty() => vec![model.into()],
        Some(service) => {
            let there = service.models.iter().filter(|id| has(id));
            there.map(|id| id.to_string()).collect()
        }
        None => match &found {
            Ok(found) if found.len() == 1 => vec![found[0].id.clone()],
            _ => vec![],
        },
    };
    let mut problem = None;
    let mut works = None;
    // On this computer, trying it could mean loading it for a minute.
    if service.is_none() && key.is_none() && is_here(&base_url) {
        works = candidates.first().cloned();
    } else {
        for id in &candidates {
            match try_out(&base_url, key, id).await {
                Ok(()) => {
                    works = Some(id.clone());
                    break;
                }
                Err(e) if is_about_key(&e) => return Err(refused(e)),
                // This model may need credit when another one does not.
                Err(e) => problem = problem.or(Some(e)),
            }
        }
    }
    // Nobody should have to do it all again because a service is busy.
    let mut note = None;
    if works.is_none() && problem.as_ref().is_some_and(is_passing) {
        works = candidates.first().cloned();
        note = problem
            .as_ref()
            .map(|e| format!("It is added, but it could not answer just now ({e:#})"));
    }
    let Some(works) = works else {
        if let Some(problem) = problem {
            if is_about_credit(&problem) {
                bail!("the key is right, but the account has no credit yet ({problem})");
            }
            return Err(problem);
        }
        let choose = found.as_mut().map(std::mem::take).unwrap_or_default();
        return Ok(json!({ "choose": choose }));
    };

    let mut id = String::new();
    hub.update_config(|config| {
        let at_it = |a: &AgentConfig| is_at(a, &base_url);
        // A new key is for everything that uses the service.
        if let Some(key) = key.filter(|_| saved.is_none()) {
            for (id, agent) in config.agents.iter_mut().filter(|(_, a)| at_it(a)) {
                agent.api_key_env = None;
                keys::set(id, Some(key))?;
            }
        }
        let only_key = service.is_some() && model.is_empty();
        let same = |a: &AgentConfig| at_it(a) && (only_key || a.model.as_ref() == Some(&works));
        if let Some((known, agent)) = config.agents.iter_mut().find(|(_, a)| same(a)) {
            agent.enabled = true;
            id = known.clone();
            return Ok(());
        }
        let label = match (service, wanted.name.trim()) {
            (_, name) if !name.is_empty() => clean_name(name)?,
            (Some(service), _) if model.is_empty() => service.name.into(),
            _ => nice_name(&works),
        };
        let label = free_label(config, &label);
        id = free_id(config, &label, &base_url);
        config.removed.remove(&id);
        // Also when there is none, because an old one may have been left behind.
        keys::set(&id, key.filter(|_| from_env.is_none()))?;
        let agent = AgentConfig {
            kind: AgentKind::Openai,
            label,
            enabled: true,
            model: Some(works.clone()),
            path: None,
            base_url: Some(base_url.clone()),
            api_key_env: from_env.clone(),
        };
        config.agents.insert(id.clone(), agent);
        Ok(())
    })?;
    Ok(json!({ "id": id, "note": note }))
}

/// Signing in to OpenRouter gives a key without anyone having to copy it. This
/// makes a secret that only we know, and the page to open.
pub fn sign_in(port: u16) -> (String, String, String) {
    let (state, secret) = (config::random_token(), config::random_token());
    let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(&secret));
    let page = format!(
        "https://openrouter.ai/auth?callback_url=http%3A%2F%2Flocalhost%3A{port}%2Fsigned-in&code_challenge={proof}&code_challenge_method=S256&key_label=Partyline&state={state}"
    );
    (state, secret, page)
}

/// Swaps what the page sent back for the key, and adds the AI.
pub async fn signed_in(hub: &Hub, code: &str, secret: &str) -> Result<()> {
    let swap = json!({ "code": code, "code_verifier": secret, "code_challenge_method": "S256" });
    let service = SERVICES.iter().find(|s| s.id == "openrouter");
    let base_url = service.context("it is in the list above")?.base_url;
    let request = reqwest::Client::new().post(format!("{base_url}/auth/keys"));
    let answer = request.json(&swap).timeout(LIST).send().await;
    let answer = went_well(answer.map_err(|_| anyhow!("OpenRouter could not be reached"))?).await?;
    let answer: Value = answer.json().await?;
    let key = answer["key"].as_str().context("OpenRouter gave no key")?;
    let wanted = Wanted {
        service: Some("openrouter".into()),
        base_url: None,
        name: String::new(),
        model: String::new(),
        key: key.into(),
    };
    add(hub, wanted).await?;
    Ok(())
}

/// Takes an AI out again, with its key. Its chats stay, for when it comes back.
pub fn remove(hub: &Hub, id: &str) -> Result<()> {
    hub.update_config(|config| {
        let agent = config.agents.get(id).context("there is no such AI")?;
        if agent.kind != AgentKind::Openai {
            bail!("this one can only be switched off");
        }
        let uses = |p: &&crate::pipeline::Pipeline| p.steps.iter().any(|s| s.agent == id);
        if let Some(pipeline) = config.pipelines.iter().find(uses) {
            bail!("the pipeline \"{}\" uses it", pipeline.name);
        }
        let removed = config.agents.remove(id);
        let base_url = removed.and_then(|a| a.base_url).unwrap_or_default();
        config.removed.insert(id.into(), tidy_url(&base_url));
        Ok(())
    })?;
    keys::set(id, None)
}

/// The models that an added AI could use instead.
pub async fn models(config: &Config, id: &str) -> Result<Value> {
    let agent = config.agents.get(id).context("there is no such AI")?;
    let base_url = agent.base_url.as_deref();
    let base_url = tidy_url(base_url.context("this one has no list of models")?);
    let key = openai::key_of(id, agent)?;
    let mut found = list(&base_url, key.as_deref()).await?;
    found.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(json!(found))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_that_cannot_chat_are_left_out() {
        let ids = |answer: Value| -> Vec<String> {
            models_in(&answer).into_iter().map(|m| m.id).collect()
        };
        let ollama = json!({ "models": [
            { "name": "qwen3:8b", "size": 5, "capabilities": ["completion", "tools"] },
            { "name": "all-minilm", "capabilities": ["embedding"] },
        ] });
        assert_eq!(ids(ollama), ["qwen3:8b"]);
        let studio = json!({ "data": [
            { "id": "qwen/qwen3-8b", "type": "llm" },
            { "id": "some-vectors", "type": "embeddings" },
            { "id": "text-embedding-nomic" },
        ] });
        assert_eq!(ids(studio), ["qwen/qwen3-8b"]);
        assert_eq!(
            ids(json!({ "data": [{ "id": "models/gemini-x" }] })),
            ["gemini-x"]
        );
        let mistral = json!([
            { "id": "mistral-small-latest", "capabilities": { "completion_chat": true } },
            { "id": "mistral-ocr", "capabilities": { "completion_chat": false } },
        ]);
        assert_eq!(ids(mistral), ["mistral-small-latest"]);
        let router = json!({ "data": [
            { "id": "a/b", "endpoints": ["/api/v1/chat/completions"], "architecture": { "output_modalities": ["text"] } },
            { "id": "a/draws", "endpoints": ["/api/v1/chat/completions"], "architecture": { "output_modalities": ["image", "text"] } },
            { "id": "a/b:batch", "endpoints": ["/api/v1/batches"] },
        ] });
        assert_eq!(ids(router), ["a/b"]);
        assert!(ids(json!({ "error": "no" })).is_empty());
    }

    #[test]
    fn names_and_addresses_are_tidied() {
        assert_eq!(nice_name("qwen3:8b"), "Qwen3 8b");
        assert_eq!(nice_name("llama3.2:latest"), "Llama3.2");
        assert_eq!(nice_name("qwen/qwen3-8b"), "Qwen3-8b");
        assert_eq!(nice_name(r"C:\Models\My Model.gguf"), "My Model.gguf");
        assert!(check_model("My Model.gguf").is_ok());
        assert!(clean_name(&nice_name("a/x@q4_k_m+very-long-name-that-goes-on-and-on")).is_ok());
        assert!(clean_name(&nice_name("::")).is_ok());
        let url = |url: &str| check_url(url).unwrap();
        assert_eq!(url(" http://localhost:8080/ "), "http://127.0.0.1:8080/v1");
        assert_eq!(url("https://a.b/v1/chat/completions"), "https://a.b/v1");
        assert!(check_url("file:///etc/passwd").is_err());
        assert_eq!(url("localhost:8080"), "http://127.0.0.1:8080/v1");
        assert_eq!(url("192.168.1.5:11434"), "http://192.168.1.5:11434/v1");
        assert_eq!(url("api.example.com/v1"), "https://api.example.com/v1");
        assert!(check_url("http://api.example.com/v1").is_err());
        assert!(!is_here("http://127.0.0.1:1@example.com/v1"));
        assert!(is_here("http://[::1]:1234/v1"));
        assert_eq!(check_key(" \"abc\"\n").unwrap(), Some("abc"));
        assert!(check_key("two words").is_err());
    }

    #[test]
    fn every_way_to_turn_a_key_down_is_understood() {
        let said = |status: u16, text: &str| {
            let status = StatusCode::from_u16(status).unwrap();
            is_about_key(&anyhow::Error::new(Refused {
                status,
                text: text.into(),
            }))
        };
        assert!(said(401, "Invalid"));
        assert!(said(400, "Please pass a valid API key"));
        assert!(said(400, "Incorrect API key provided."));
        assert!(said(400, "Invalid Auth key."));
        assert!(!said(400, "max_tokens is too large"));
        assert!(!said(402, "Insufficient Balance"));
        assert!(!said(429, "quota for this API key is used up"));
    }
}
