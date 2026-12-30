use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use crate::config::Config;
use crate::process::{self, Hub};
use crate::{connect, mcp, server, window};

/// One room for Claude, ChatGPT and other AIs.
///
/// Run it with nothing after it to open the window.
#[derive(Parser)]
#[command(name = "partyline", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the window (this is what happens without a command)
    Open {
        /// Use the web browser instead of a window
        #[arg(long)]
        browser: bool,
    },
    /// Connect your AI apps, so that they can use the room from their own chats
    Connect {
        /// Do it without asking about each app
        #[arg(long)]
        yes: bool,
        /// Take Partyline out of the apps again
        #[arg(long)]
        remove: bool,
        /// Only print what to paste into other AI apps
        #[arg(long)]
        show: bool,
    },
    /// Let another computer in, and print the invite code to use there
    Share {
        /// Stop letting other computers in
        #[arg(long)]
        off: bool,
        /// Make old invite codes useless and print a new one
        #[arg(long, conflicts_with = "off")]
        reset: bool,
    },
    /// Join the hub on another computer
    Join { code: String },
    /// Go back to this computer's own hub
    Leave,
    /// Ask one of the AIs something from the command line
    Ask {
        /// claude, chatgpt or another AI from your settings
        who: String,
        question: Vec<String>,
    },
    /// Show what is running
    Status,
    /// Close the hub that runs in the background
    Stop,
    /// Run the hub in this terminal
    Serve {
        /// Close by itself when nobody has used it for half an hour
        #[arg(long, hide = true)]
        background: bool,
    },
    /// What AI apps start to connect to the room (they run it for you)
    Mcp {
        /// The name the app gets in the room
        #[arg(long = "as", default_value = "ai-app")]
        name: String,
    },
}

/// `show_error` is how a problem reaches the person.
pub fn main(show_error: fn(&str)) -> ExitCode {
    let result = match Cli::parse().command {
        // The window needs the main thread for itself.
        None => window::open(false),
        Some(Command::Open { browser }) => window::open(browser),
        Some(command) => tokio::runtime::Runtime::new()
            .map_err(Into::into)
            .and_then(|runtime| {
                let result = runtime.block_on(run(command));
                // Does not wait for threads that are stuck reading input.
                runtime.shutdown_background();
                result
            }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            show_error(&format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Open { .. } => unreachable!("handled before the runtime starts"),
        Command::Serve { background } => server::serve(background).await,
        Command::Mcp { name } => mcp::stdio(name).await,
        Command::Connect { yes, remove, show } => connect::run(yes, remove, show),
        Command::Share { off: true, .. } => {
            api("/local/share", json!({ "on": false })).await?;
            say("Other computers can no longer get in.");
            Ok(())
        }
        Command::Share { reset, .. } => {
            let mut answer = api("/local/share", json!({ "on": true })).await?;
            if reset {
                answer = api("/local/invite/reset", json!({})).await?;
            }
            say("On the other computer, install Partyline and run:\n");
            say(&format!(
                "partyline join {}\n",
                answer["invite"].as_str().unwrap_or_default()
            ));
            say("Treat the code like a password: whoever has it can read and write in your rooms.");
            Ok(())
        }
        Command::Join { code } => {
            let answer = api("/local/join", json!({ "code": code })).await?;
            say(&format!(
                "Joined {}. The window and your AI apps on this computer now use its rooms.",
                answer["joined"].as_str().unwrap_or("the other computer")
            ));
            Ok(())
        }
        Command::Leave => {
            api("/local/leave", json!({})).await?;
            say("Back on this computer's own rooms.");
            Ok(())
        }
        Command::Ask { who, question } => {
            let question = question.join(" ");
            let answer = api(
                "/api/op",
                json!({ "app": "terminal", "op": "ask", "who": who, "question": question, "seconds": 50 }),
            )
            .await?;
            match answer["answer"].as_str() {
                Some(text) => say(text),
                None => say("It is still writing. The answer will be in the window."),
            }
            Ok(())
        }
        Command::Status => status().await,
        Command::Stop => {
            let Some(config) = Config::load()? else {
                say("The hub is not running.");
                return Ok(());
            };
            let http = process::http();
            if process::ping(&http, config.port, Some(&config)).await != Hub::Running {
                say("The hub is not running.");
                return Ok(());
            }
            post(&http, &config, "/local/quit", json!({})).await?;
            process::wait_until_off(&http, &config).await;
            say("The hub is closed.");
            Ok(())
        }
    }
}

async fn status() -> Result<()> {
    let http = process::http();
    let Some(config) = Config::load()? else {
        say("The hub has not been started on this computer yet.");
        return Ok(());
    };
    if process::ping(&http, config.port, Some(&config)).await != Hub::Running {
        say("The hub is not running. It starts by itself when something needs it.");
        return Ok(());
    }
    let info: Value = http
        .get(format!("http://127.0.0.1:{}/local/info", config.port))
        .bearer_auth(&config.owner_token)
        .send()
        .await?
        .json()
        .await?;
    say(&format!("Hub: running on port {}", config.port));
    match info["joined"].as_str() {
        Some(host) => say(&format!("Rooms: on {host}")),
        None => {
            say("Rooms: on this computer");
            say(&format!(
                "Other computers: {}",
                if info["sharing"] == true {
                    "can join with an invite"
                } else {
                    "cannot join"
                }
            ));
        }
    }
    for agent in info["agents"].as_array().into_iter().flatten() {
        let label = agent["label"].as_str().unwrap_or("?");
        let word = match (agent["enabled"] == true, agent["found"] == true) {
            (false, _) => "switched off",
            (true, true) => "ready",
            (true, false) => "not found on this computer",
        };
        say(&format!("{label}: {word}"));
    }
    Ok(())
}

async fn api(path: &str, body: Value) -> Result<Value> {
    let http = process::http();
    let config = process::ensure_hub(&http).await?;
    post(&http, &config, path, body).await
}

pub async fn post(
    http: &reqwest::Client,
    config: &Config,
    path: &str,
    body: Value,
) -> Result<Value> {
    let answer = http
        .post(format!("http://127.0.0.1:{}{path}", config.port))
        .bearer_auth(&config.owner_token)
        .timeout(Duration::from_secs(80))
        .json(&body)
        .send()
        .await?;
    let ok = answer.status().is_success();
    let body: Value = answer
        .json()
        .await
        .map_err(|_| anyhow!("the hub gave an answer that makes no sense"))?;
    if !ok {
        bail!(
            "{}",
            body["error"].as_str().unwrap_or("the hub gave an error")
        );
    }
    Ok(body)
}

/// Prints a line, and does not mind if nobody is reading.
pub fn say(text: &str) {
    let _ = writeln!(std::io::stdout(), "{text}");
}
