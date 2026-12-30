//! Joining hubs on different computers.
//!
//! This uses iroh: both computers dial out, and iroh finds the shortest path
//! between them. On one Wi-Fi that is a direct connection. Elsewhere it opens
//! a direct path through both routers when it can and passes the traffic
//! through a relay when it cannot. Either way it is encrypted from one hub to
//! the other, and there is nothing to set up on a router.
//!
//! Each web request travels as its own stream. The first stream on a new
//! connection carries the invite's secret, and nothing else is accepted before
//! that has been checked.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::Body;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::{Request, Response};
use hyper_util::rt::TokioIo;
use iroh::endpoint::{Connection, IncomingAddr, presets};
use iroh::{Endpoint, EndpointAddr};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Link};
use crate::hub::Hub;
use crate::server::COMPUTER_HEADER;

const ALPN: &[u8] = b"partyline/1";
const PREFIX: &str = "partyline-";
const HELLO_LIMIT: Duration = Duration::from_secs(6);
/// Connections that have not shown an invite yet: in all, and from one address.
const KNOCKING: usize = 64;
const KNOCKING_EACH: usize = 4;
const DIAL_LIMIT: Duration = Duration::from_secs(20);

#[derive(Serialize, Deserialize)]
struct Invite {
    #[serde(rename = "a")]
    addr: EndpointAddr,
    #[serde(rename = "t")]
    token: String,
    #[serde(rename = "n")]
    host_name: String,
}

pub fn computer_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(find_computer_name).clone()
}

fn find_computer_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        // Macs have neither of these.
        .or_else(|| {
            let out = std::process::Command::new("hostname").output().ok()?;
            let name = String::from_utf8(out.stdout).ok()?;
            Some(name.trim().trim_end_matches(".local").to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "the other computer".into())
}

pub fn parse_invite(code: &str) -> Result<Link> {
    let code: String = code.split_whitespace().collect();
    let body = code
        .strip_prefix(PREFIX)
        .context("that is not an invite code: it should start with \"partyline-\"")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(body)
        .ok()
        .context("the invite code is damaged, copy all of it again")?;
    let invite: Invite = serde_json::from_slice(&bytes)
        .ok()
        .context("the invite code is damaged, copy all of it again")?;
    Ok(Link {
        addr: invite.addr,
        token: invite.token,
        host_name: invite.host_name,
    })
}

async fn endpoint(config: &Config) -> Result<Endpoint> {
    Endpoint::builder(presets::N0)
        .secret_key(config.secret_key()?)
        .alpns(vec![ALPN.to_vec()])
        // Finds the other computer on the same Wi-Fi even with no internet.
        .address_lookup(MdnsAddressLookup::builder())
        .bind()
        .await
        .map_err(|e| anyhow::anyhow!("could not open the link: {e}"))
}

/// The side that owns the rooms.
pub struct Host {
    endpoint: Endpoint,
    stop: CancellationToken,
}

impl Host {
    pub async fn open(hub: Arc<Hub>) -> Result<Self> {
        let config = hub.config();
        let endpoint = endpoint(&config).await?;
        let stop = CancellationToken::new();
        tokio::spawn({
            let endpoint = endpoint.clone();
            let stop = stop.clone();
            async move {
                let knocking = Knocking::default();
                loop {
                    let incoming = tokio::select! {
                        _ = stop.cancelled() => break,
                        incoming = endpoint.accept() => match incoming {
                            Some(incoming) => incoming,
                            None => break,
                        },
                    };
                    let Some(knock) = knocking.enter(incoming.remote_addr()) else {
                        incoming.refuse();
                        continue;
                    };
                    let hub = hub.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        let greeted = tokio::time::timeout(HELLO_LIMIT, async {
                            let connection = incoming.await?;
                            let ok = greet(&connection, &hub).await?;
                            anyhow::Ok((connection, ok))
                        });
                        let Ok(Ok((connection, true))) = greeted.await else {
                            return;
                        };
                        // It has an invite, so it no longer takes up a place.
                        drop(knock);
                        tokio::select! {
                            _ = stop.cancelled() => connection.close(1u32.into(), b"closed"),
                            _ = carry(&connection, hub.config().port) => {}
                        }
                    });
                }
            }
        });
        Ok(Host { endpoint, stop })
    }

    /// The code to type into the other computer.
    pub async fn invite(&self, config: &Config) -> Result<String> {
        // Without internet there is no relay, and the local address is enough.
        let _ = tokio::time::timeout(Duration::from_secs(5), self.endpoint.online()).await;
        let invite = Invite {
            addr: self.endpoint.addr(),
            token: config.guest_token.clone(),
            host_name: computer_name(),
        };
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invite)?)
        ))
    }

    pub async fn close(self) {
        self.stop.cancel();
        // Lets the goodbye reach the other side.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.endpoint.close()).await;
    }
}

/// Counts who is at the door, so that one machine cannot fill it.
#[derive(Clone, Default)]
struct Knocking(Arc<std::sync::Mutex<Vec<String>>>);

struct Knock(Knocking, String);

impl Knocking {
    fn enter(&self, from: IncomingAddr) -> Option<Knock> {
        let from = match from {
            IncomingAddr::Ip(addr) => addr.ip().to_string(),
            other => format!("{other:?}"),
        };
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let same = all.iter().filter(|a| **a == from).count();
        if all.len() >= KNOCKING || same >= KNOCKING_EACH {
            return None;
        }
        all.push(from.clone());
        Some(Knock(self.clone(), from))
    }
}

impl Drop for Knock {
    fn drop(&mut self) {
        let mut all = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = all.iter().position(|a| *a == self.1) {
            all.swap_remove(at);
        }
    }
}

/// Checks the secret on the first stream.
async fn greet(connection: &Connection, hub: &Hub) -> Result<bool> {
    let (mut send, mut recv) = connection.accept_bi().await?;
    let token = recv.read_to_end(256).await?;
    if !crate::server::same_secret(&token, hub.config().guest_token.as_bytes()) {
        connection.close(2u32.into(), b"wrong invite");
        return Ok(false);
    }
    send.write_all(b"ok").await?;
    send.finish()?;
    Ok(true)
}

/// Passes each stream to this hub's own web server, which checks the secret
/// again on every request.
async fn carry(connection: &Connection, port: u16) {
    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
        tokio::spawn(async move {
            let Ok(mut local) = TcpStream::connect(("127.0.0.1", port)).await else {
                return;
            };
            let _ = local.set_nodelay(true);
            let (mut from_local, mut to_local) = local.split();
            let up = async {
                let _ = tokio::io::copy(&mut recv, &mut to_local).await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut to_local).await;
            };
            let down = async {
                let _ = tokio::io::copy(&mut from_local, &mut send).await;
                let _ = send.finish();
            };
            // When the answer is done, or the asker has gone away, both ends
            // are closed.
            tokio::pin!(up, down);
            tokio::select! {
                _ = &mut down => {}
                _ = &mut up => down.await,
            }
        });
    }
}

/// The side that joined. Requests to this computer are passed on to the host.
pub struct Guest {
    endpoint: Endpoint,
    link: Link,
    connection: Mutex<Option<Connection>>,
}

impl Guest {
    pub async fn open(config: &Config) -> Result<Self> {
        Ok(Guest {
            endpoint: endpoint(config).await?,
            link: config
                .link
                .clone()
                .context("this computer has not joined a hub")?,
            connection: Mutex::new(None),
        })
    }

    pub fn host_name(&self) -> &str {
        &self.link.host_name
    }

    pub fn host_id(&self) -> String {
        self.link.addr.id.to_string()
    }

    async fn connection(&self) -> Result<Connection> {
        let mut slot = self.connection.lock().await;
        if let Some(open) = slot.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(open.clone());
        }
        let dial = async {
            let connection = self.endpoint.connect(self.link.addr.clone(), ALPN).await?;
            let (mut send, mut recv) = connection.open_bi().await?;
            send.write_all(self.link.token.as_bytes()).await?;
            send.finish()?;
            match recv.read_to_end(16).await {
                Ok(answer) if answer == b"ok" => Ok(connection),
                _ => bail!(
                    "{} no longer accepts this invite. Ask for a new code",
                    self.link.host_name
                ),
            }
        };
        let connection = tokio::time::timeout(DIAL_LIMIT, dial)
            .await
            .map_err(|_| anyhow::anyhow!("{} did not answer", self.link.host_name))?
            .map_err(|e| match e.to_string() {
                known if known.contains("invite") => e,
                _ => anyhow::anyhow!(
                    "could not reach {}. It may be off, offline or no longer sharing",
                    self.link.host_name
                ),
            })?;
        *slot = Some(connection.clone());
        Ok(connection)
    }

    /// Sends one web request to the host and returns its answer, which may
    /// keep streaming.
    pub async fn forward(&self, mut request: Request<Body>) -> Result<Response<Body>> {
        let connection = self.connection().await?;
        let (send, recv) = match connection.open_bi().await {
            Ok(streams) => streams,
            Err(_) => {
                // It dropped since the last request. One new try.
                self.connection.lock().await.take();
                self.connection().await?.open_bi().await?
            }
        };
        let stream = TokioIo::new(tokio::io::join(recv, send));
        let (mut sender, driver) = hyper::client::conn::http1::handshake(stream).await?;
        tokio::spawn(driver);
        let headers = request.headers_mut();
        for name in [http::header::CONNECTION, http::header::ORIGIN] {
            headers.remove(name);
        }
        headers.insert(http::header::HOST, "127.0.0.1".parse()?);
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Bearer {}", self.link.token).parse()?,
        );
        headers.insert(http::header::CONNECTION, "close".parse()?);
        headers.remove(COMPUTER_HEADER);
        if let Ok(name) = computer_name().parse() {
            headers.insert(COMPUTER_HEADER, name);
        }
        // The host only needs the path, not this computer's address.
        *request.uri_mut() = request
            .uri()
            .path_and_query()
            .map_or("/", |p| p.as_str())
            .parse()?;
        Ok(sender.send_request(request).await?.map(Body::new))
    }

    pub async fn close(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(3), self.endpoint.close()).await;
    }
}

/// Tries an invite before it is saved, so that a wrong code is noticed at once.
pub async fn test_invite(config: &Config, link: &Link) -> Result<()> {
    let mut config = config.clone();
    config.link = Some(link.clone());
    // A separate identity, so that nothing already open gets in the way.
    config.link_key = crate::config::random_token();
    let guest = Guest::open(&config).await?;
    let result = guest.connection().await.map(|_| ());
    guest.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_invites_are_explained() {
        for bad in ["", "hello", "partyline-", "partyline-!!!", "partyline-aGk"] {
            assert!(parse_invite(bad).is_err(), "{bad} was accepted");
        }
    }
}
