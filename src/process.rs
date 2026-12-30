//! Finding the hub, and starting it when it is not running.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::{self, Config, DEFAULT_PORT};

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hub {
    Running,
    Off,
    /// Something holds the port but does not answer: the hub is starting or
    /// closing.
    Slow,
    /// A Partyline that does not know this person's key. On a shared computer
    /// that is someone else's.
    Foreign,
    /// Something else is using the port.
    Stranger,
}

/// A client that never goes through a proxy: everything here is local.
pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_millis(400))
        .build()
        .expect("a plain HTTP client can always be made")
}

/// Looks who is on the port. The hub has to prove that it is this person's own
/// before anyone sends it a key.
pub async fn ping(http: &reqwest::Client, port: u16, config: Option<&Config>) -> Hub {
    // Windows keeps trying for two seconds when nobody listens. On this
    // computer an answer takes far less than a millisecond.
    let knock = tokio::net::TcpStream::connect(("127.0.0.1", port));
    match tokio::time::timeout(Duration::from_millis(200), knock).await {
        Ok(Ok(_)) => {}
        _ => return Hub::Off,
    }
    let nonce = config::random_token();
    let url = format!("http://127.0.0.1:{port}/local/ping?nonce={nonce}");
    match http.get(url).timeout(Duration::from_secs(3)).send().await {
        Ok(answer) => match answer.json::<Value>().await {
            Ok(body) if body["app"] == "partyline" => match config {
                Some(config) if body["proof"] == config.proof(&nonce) => Hub::Running,
                _ => Hub::Foreign,
            },
            _ => Hub::Stranger,
        },
        Err(e) if e.is_connect() => Hub::Off,
        Err(_) => Hub::Slow,
    }
}

/// Makes sure a hub is running and returns how to reach it.
pub async fn ensure_hub(http: &reqwest::Client) -> Result<Config> {
    let begin = Instant::now();
    let mut started = false;
    loop {
        let config = Config::load()?;
        let port = config
            .as_ref()
            .map(|c| c.port)
            .or_else(config::port_override)
            .unwrap_or(DEFAULT_PORT);
        let state = ping(http, port, config.as_ref()).await;
        // A hub that starts for the first time has the port a moment before
        // it has its settings.
        let settled = begin.elapsed() > Duration::from_millis(1500);
        match (state, config) {
            (Hub::Running, Some(config)) => return Ok(config),
            (Hub::Off, _) if !started => {
                start()?;
                started = true;
            }
            (Hub::Stranger, None) | (Hub::Foreign, None)
                if (state == Hub::Stranger || settled) && config::port_override().is_none() =>
            {
                Config::create(free_port()?)?;
                started = false;
            }
            (Hub::Stranger | Hub::Foreign, _) if settled => bail!(
                "another program is using port {port}. Set a different \"port\" in {}",
                config::config_path().display()
            ),
            _ => {}
        }
        if begin.elapsed() > Duration::from_secs(15) {
            bail!("the hub did not start. Run \"partyline serve\" to see why");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn free_port() -> Result<u16> {
    (DEFAULT_PORT + 1..DEFAULT_PORT + 100)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .context("no free port was found")
}

/// Waits until a hub that was told to close has let go of the port.
pub async fn wait_until_off(http: &reqwest::Client, config: &Config) {
    for _ in 0..100 {
        if ping(http, config.port, Some(config)).await == Hub::Off {
            return;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

/// Starts the hub on its own, so that it outlives whoever asked for it.
fn start() -> Result<()> {
    let program = std::env::current_exe()?;
    let make = || {
        let mut command = Command::new(&program);
        command
            .args(["serve", "--background"])
            .current_dir(config::ensure_home()?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        anyhow::Ok(command)
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        keep_own_output();
        const NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = CREATE_NO_WINDOW | NEW_PROCESS_GROUP;
        // Apps often end everything they started when they close. Leaving
        // their group is not always allowed, so there is a second try.
        let mut command = make()?;
        if command
            .creation_flags(flags | BREAKAWAY_FROM_JOB)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        make()?
            .creation_flags(flags)
            .spawn()
            .context("starting the hub")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        make()?
            .process_group(0)
            .spawn()
            .context("starting the hub")?;
    }
    Ok(())
}

/// On Windows a new program also gets hold of the pipes that this one writes
/// to. The hub would keep them open, and whoever reads them would wait for as
/// long as the hub runs.
#[cfg(windows)]
fn keep_own_output() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const INHERIT: u32 = 1;
    // Input, output and errors.
    for which in [-10i32, -11, -12] {
        // Both calls only fail, and do no harm, when there is no such handle.
        unsafe { SetHandleInformation(GetStdHandle(which as u32), INHERIT, 0) };
    }
}
