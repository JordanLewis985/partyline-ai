//! Settings on disk. Everything lives in one folder, `~/.partyline`.
//!
//! The home folder is used on purpose instead of AppData: programs started by
//! packaged Windows apps (the Claude and ChatGPT apps are both packaged) see a
//! private copy of AppData, so two apps would end up with two different hubs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::pipeline::{self, Pipeline};

pub const DEFAULT_PORT: u16 = 7717;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    /// The Claude Code program, using whatever account it is signed in to.
    Claude,
    /// The Codex program that ships with the ChatGPT app, using its sign-in.
    Chatgpt,
    /// Any server that speaks the OpenAI chat completions format (Ollama,
    /// LM Studio, OpenRouter, Gemini's compatible endpoint and so on).
    Openai,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub kind: AgentKind,
    pub label: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Full path to the program, when it is not found on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Name of the environment variable that holds the key, for whoever does
    /// not want it saved. One that is pasted in the window is in `keys`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

fn yes() -> bool {
    true
}

/// Set on a computer that has joined someone else's hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub addr: iroh::EndpointAddr,
    pub token: String,
    pub host_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub port: u16,
    pub owner_token: String,
    pub guest_token: String,
    #[serde(default = "default_human")]
    pub human_name: String,
    #[serde(default = "default_ai_turns")]
    pub max_ai_turns: u32,
    #[serde(default)]
    pub share: bool,
    /// Private key for the encrypted link, base64.
    pub link_key: String,
    /// Extra host names allowed to reach `/mcp`, for people who put a tunnel
    /// in front of the hub.
    #[serde(default)]
    pub public_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    pub agents: BTreeMap<String, AgentConfig>,
    /// The added AIs that were taken out again, and where they were. Their chats
    /// are still there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed: BTreeMap<String, String>,
    #[serde(default = "pipeline::examples")]
    pub pipelines: Vec<Pipeline>,
}

fn default_human() -> String {
    "Human".into()
}

fn default_ai_turns() -> u32 {
    6
}

pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system has no randomness source");
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("PARTYLINE_HOME") {
        return PathBuf::from(dir);
    }
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".partyline")
}

pub fn config_path() -> PathBuf {
    home().join("config.json")
}

impl Config {
    fn fresh() -> Self {
        let agent = |kind, label: &str| AgentConfig {
            kind,
            label: label.into(),
            enabled: true,
            model: None,
            path: None,
            base_url: None,
            api_key_env: None,
        };
        Config {
            port: DEFAULT_PORT,
            owner_token: random_token(),
            guest_token: random_token(),
            human_name: default_human(),
            max_ai_turns: default_ai_turns(),
            share: false,
            link_key: random_token(),
            public_hosts: vec![],
            link: None,
            agents: BTreeMap::from([
                ("claude".to_string(), agent(AgentKind::Claude, "Claude")),
                ("chatgpt".to_string(), agent(AgentKind::Chatgpt, "ChatGPT")),
            ]),
            removed: BTreeMap::new(),
            pipelines: pipeline::examples(),
        }
    }

    pub fn load() -> Result<Option<Self>> {
        let path = config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut config: Config = serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid", path.display()))?;
        // Names are matched in small letters everywhere.
        config.agents = config
            .agents
            .into_iter()
            .map(|(id, agent)| (id.to_lowercase(), agent))
            .collect();
        if let Some(port) = port_override() {
            config.port = port;
        }
        Ok(Some(config))
    }

    pub fn load_or_create() -> Result<Self> {
        if let Some(config) = Self::load()? {
            return Ok(config);
        }
        Self::create(port_override().unwrap_or(DEFAULT_PORT))
    }

    /// Writes the first settings. When two programs do this at the same
    /// moment, both end up with the ones that were written first.
    pub fn create(port: u16) -> Result<Self> {
        let config = Config {
            port,
            ..Self::fresh()
        };
        let path = config_path();
        let draft = path.with_extension(format!("{}.new", std::process::id()));
        write_private(&draft, serde_json::to_string_pretty(&config)?.as_bytes())?;
        // Unlike a rename, a link never replaces a file that is already there.
        let linked = std::fs::hard_link(&draft, &path);
        if linked.is_err() && !path.exists() {
            // Some disks have no links.
            std::fs::rename(&draft, &path)?;
        }
        let _ = std::fs::remove_file(&draft);
        Self::load()?.context("the settings could not be saved")
    }

    /// Shows that a hub knows the owner's key, without showing the key.
    pub fn proof(&self, nonce: &str) -> String {
        let key = blake3::hash(self.owner_token.as_bytes());
        blake3::keyed_hash(key.as_bytes(), nonce.as_bytes())
            .to_hex()
            .to_string()
    }

    pub fn save(&self) -> Result<()> {
        write_private(
            &config_path(),
            serde_json::to_string_pretty(self)?.as_bytes(),
        )
    }

    pub fn secret_key(&self) -> Result<iroh::SecretKey> {
        let bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&self.link_key)
            .ok()
            .and_then(|b| b.try_into().ok())
            .context("link_key in config.json is damaged")?;
        Ok(iroh::SecretKey::from_bytes(&bytes))
    }
}

/// The port to use before any config exists.
pub fn port_override() -> Option<u16> {
    std::env::var("PARTYLINE_PORT").ok()?.parse().ok()
}

/// Creates the data folder, readable only by this user where the system
/// supports that.
pub fn ensure_home() -> Result<PathBuf> {
    let dir = home();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Writes a whole file or nothing: a crash can never leave half a file.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    ensure_home()?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("saving {}", path.display()))
}
