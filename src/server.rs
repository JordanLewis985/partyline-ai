//! The web server: the window's pages, its API, and the MCP address.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::{Stream, StreamExt};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::add;
use crate::agents::{chatgpt, find_program, forget_programs};
use crate::config::{AgentConfig, AgentKind, Config};
use crate::connect;
use crate::hub::{GUEST_MARK, Hub, Kind, NewMessage, Via, clean_name, is_chat};
use crate::link::{self, Guest, Host};
use crate::mcp::{Backend, ChatTools, Tools};
use crate::ops;
use crate::past;
use crate::pipeline::{MAX_PIPELINES, Pipeline};

/// A hub that was started by an app, not by a person, closes after this.
const BACKGROUND_IDLE: Duration = Duration::from_secs(30 * 60);
const CODE_LIFE: Duration = Duration::from_secs(120);
/// Making a new account takes a while.
const SIGN_IN_LIFE: Duration = Duration::from_secs(60 * 60);
/// Set by a hub that passes a request on to the one it has joined.
pub const COMPUTER_HEADER: &str = "x-partyline-computer";

pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The person whose computer this is.
    Owner,
    /// Someone who joined with an invite. Can talk, cannot change settings.
    Guest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Run,
    Restart,
    Stop,
}

pub struct App {
    hub: Arc<Hub>,
    /// Set while this computer is joined to another one.
    guest: Option<Guest>,
    host: Mutex<Option<Host>>,
    next: watch::Sender<Phase>,
    /// Codes that let one page in, once.
    codes: std::sync::Mutex<Vec<(String, Instant)>>,
    signing_in: std::sync::Mutex<SigningIn>,
    /// Ends the endless answers, so that open windows notice a restart.
    closing: CancellationToken,
}

type Shared = Arc<App>;

/// Sign-ins at OpenRouter that went to the browser.
#[derive(Default)]
struct SigningIn {
    /// What comes back with the person, our secret, and when they went.
    open: Vec<(String, String, Instant)>,
    problem: Option<String>,
    /// How many came back, so that the window sees when one did.
    came_back: u32,
}

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type Api<T = Json<Value>> = Result<T, ApiError>;

fn owner_only(role: Role) -> Api<()> {
    match role {
        Role::Owner => Ok(()),
        Role::Guest => Err(ApiError(
            StatusCode::FORBIDDEN,
            "only the computer that runs the hub can do that".into(),
        )),
    }
}

/// Runs the hub until it is told to stop.
pub async fn serve(background: bool) -> Result<()> {
    let port = Config::load()?
        .map(|c| c.port)
        .or_else(crate::config::port_override)
        .unwrap_or(crate::config::DEFAULT_PORT);
    // Taking the port comes first: it decides which of two hubs started at
    // the same moment gets to run and to create the settings.
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("port {port} is in use; a hub may already be running"))?;
    listener.set_nonblocking(true)?;
    let door = Door(Arc::new(tokio::net::TcpListener::from_std(listener)?));
    loop {
        let config = Config::load_or_create()?;
        if run_once(door.clone(), config, background).await? == Phase::Stop {
            return Ok(());
        }
    }
}

/// The open port. It stays the same one when the hub restarts itself.
#[derive(Clone)]
struct Door(Arc<tokio::net::TcpListener>);

impl axum::serve::Listener for Door {
    type Io = tokio::net::TcpStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((stream, from)) => {
                    // Send small pieces at once instead of saving them up.
                    let _ = stream.set_nodelay(true);
                    return (stream, from);
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

async fn run_once(door: Door, config: Config, background: bool) -> Result<Phase> {
    let hub = Hub::open(config.clone())?;
    let guest = match config.link {
        Some(_) => Some(Guest::open(&config).await?),
        None => None,
    };
    let (next, mut watch) = watch::channel(Phase::Run);
    let app = Arc::new(App {
        hub: hub.clone(),
        guest,
        host: Mutex::new(None),
        next,
        codes: Default::default(),
        signing_in: Default::default(),
        closing: CancellationToken::new(),
    });
    if config.share && app.guest.is_none() {
        // The rooms work without the link, so a failure here is not fatal.
        match Host::open(hub.clone()).await {
            Ok(host) => *app.host.lock().await = Some(host),
            Err(e) => eprintln!("sharing is off: {e:#}"),
        }
    }
    let mut server = tokio::spawn(
        axum::serve(door, router(app.clone()))
            .with_graceful_shutdown(app.closing.clone().cancelled_owned())
            .into_future(),
    );
    // What was not put right when the hub was last closed, and since then.
    let tidying = hub.clone();
    let tidying = tokio::spawn(async move {
        loop {
            for agent in tidying.config().agents.values() {
                if agent.kind == AgentKind::Chatgpt {
                    chatgpt::tidy(agent).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(120)).await;
        }
    });
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let outcome = loop {
        tokio::select! {
            changed = watch.changed() => {
                changed?;
                let next = *watch.borrow();
                if next != Phase::Run {
                    break next;
                }
            }
            _ = tick.tick() => {
                if background && !hub.config().share && hub.idle_for() > BACKGROUND_IDLE {
                    break Phase::Stop;
                }
            }
            _ = tokio::signal::ctrl_c() => break Phase::Stop,
        }
    };
    let chats = hub.chats().into_iter().map(|c| c.id);
    for room in hub.rooms().into_iter().chain(chats) {
        hub.agents.forget_room(&room);
    }
    tidying.abort();
    // Connections that stay open would keep talking to the old rooms, so they
    // are finished off. The request that asked for this still gets its answer.
    app.closing.cancel();
    if let Some(host) = app.host.lock().await.take() {
        host.close().await;
    }
    if let Some(guest) = &app.guest {
        guest.close().await;
    }
    if tokio::time::timeout(Duration::from_millis(400), &mut server)
        .await
        .is_err()
    {
        server.abort();
    }
    chatgpt::settle().await;
    Ok(outcome)
}

fn router(app: Shared) -> Router {
    let mut mcp_config = StreamableHttpServerConfig::default();
    mcp_config.legacy_session_mode = false;
    mcp_config.json_response = true;
    // The hub checks the address and the secret itself, below.
    let mcp_config = mcp_config.disable_allowed_hosts();
    let hub = app.hub.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Tools::new(Backend::Hub(hub.clone()), "ai-app".into(), None)),
        Arc::new(NeverSessionManager::default()),
        mcp_config,
    );

    let hub = app.hub.clone();
    let mut chat_config = StreamableHttpServerConfig::default();
    chat_config.legacy_session_mode = false;
    chat_config.json_response = true;
    let chat_mcp = Router::new()
        .route_service(
            "/chat-mcp",
            StreamableHttpService::new(
                move || Ok(ChatTools::new(hub.clone())),
                Arc::new(NeverSessionManager::default()),
                chat_config.disable_allowed_hosts(),
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            chat_guard,
        ));

    // Requests that go to the other computer once this one has joined it.
    let shared = Router::new()
        .route("/api/state", get(state))
        .route("/api/messages", get(messages).post(send))
        .route("/api/events", get(events))
        .route("/api/chats", post(create_chat))
        .route("/api/past/{agent}", get(past_chats))
        .route("/api/past/{agent}/{id}", get(past_chat))
        .route("/api/rooms", post(create_room))
        .route("/api/rooms/{room}", delete(delete_room))
        .route("/api/stop", post(stop))
        .route("/api/continue", post(continue_run))
        .route("/api/pipelines", post(save_pipeline))
        .route("/api/pipelines/{name}", delete(delete_pipeline))
        .route("/api/op", post(op))
        .route_service("/mcp", mcp)
        .layer(axum::middleware::from_fn_with_state(app.clone(), pass_on));

    let local = Router::new()
        .route("/local/info", get(local_info))
        .route("/local/settings", post(settings))
        .route("/local/ais", get(offers).post(add_ai))
        .route("/local/sign-in", post(sign_in))
        .route("/local/ais/{id}", get(ai_models).delete(remove_ai))
        .route("/local/connect", post(connect_apps))
        .route("/local/share", post(share))
        .route("/local/invite/reset", post(reset_invite))
        .route("/local/join", post(join))
        .route("/local/leave", post(leave))
        .route("/local/code", post(make_code))
        .route("/local/quit", post(quit));

    shared
        .merge(local)
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard))
        .merge(chat_mcp)
        .route("/local/ping", get(ping))
        .route("/local/enter", post(enter))
        .route("/signed-in", get(signed_in))
        .route(
            "/",
            get(|| page("text/html; charset=utf-8", include_str!("../ui/index.html"))),
        )
        .route(
            "/app.js",
            get(|| {
                page(
                    "text/javascript; charset=utf-8",
                    include_str!("../ui/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| page("text/css; charset=utf-8", include_str!("../ui/style.css"))),
        )
        .route(
            "/icon.svg",
            get(|| page("image/svg+xml", include_str!("../ui/icon.svg"))),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            known_address,
        ))
        .with_state(app)
}

async fn page(kind: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        body,
    )
}

/// The host name in an address, without its port.
fn host_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    authority.split(':').next().unwrap_or("")
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Refuses requests that a web page elsewhere tricked the browser into
/// sending. Such requests give away where they came from.
async fn known_address(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let refuse = |why: &str| ApiError(StatusCode::FORBIDDEN, why.into()).into_response();
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or(request.uri().authority().map(|a| a.as_str()))
        .map(|h| host_of(h).to_lowercase())
        .unwrap_or_default();
    let public = app.hub.config().public_hosts.contains(&host);
    if !public && !is_loopback(&host) {
        return refuse("unknown address");
    }
    if public && request.uri().path() != "/mcp" {
        return refuse("only /mcp is open to the outside");
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        let from = origin
            .split_once("://")
            .map_or("", |(_, authority)| host_of(authority));
        let same = if public {
            from == host
        } else {
            is_loopback(from)
        };
        if !same {
            return refuse("requests from other web pages are not allowed");
        }
    }
    let mut request = request;
    request.extensions_mut().insert(Public(public));
    next.run(request).await
}

#[derive(Clone, Copy)]
struct Public(bool);

/// Which computer a request came from, when it was not this one.
#[derive(Clone)]
pub struct Computer(pub Option<String>);

/// Every request needs a secret: the owner's, or the one from an invite.
async fn guard(State(app): State<Shared>, mut request: Request, next: Next) -> Response {
    let config = app.hub.config();
    let from_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::to_string);
    // Some AI apps can only be given an address, so for them the secret may
    // be part of it.
    let from_address = (request.uri().path() == "/mcp")
        .then(|| request.uri().query().and_then(|q| query_value(q, "key")))
        .flatten();
    let given = from_header.or(from_address).unwrap_or_default();
    let public = matches!(request.extensions().get(), Some(Public(true)));
    let role = if !public && same_secret(given.as_bytes(), config.owner_token.as_bytes()) {
        Role::Owner
    } else if same_secret(given.as_bytes(), config.guest_token.as_bytes()) {
        Role::Guest
    } else {
        return ApiError(StatusCode::UNAUTHORIZED, "wrong or missing key".into()).into_response();
    };
    app.hub.touch();
    let computer = (role == Role::Guest).then(|| {
        request
            .headers()
            .get(COMPUTER_HEADER)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("guest")
            .to_string()
    });
    request.extensions_mut().insert(role);
    request.extensions_mut().insert(Computer(computer));
    next.run(request).await
}

/// The AI in a chat has a key of its own, which opens only its own tools.
async fn chat_guard(State(app): State<Shared>, mut request: Request, next: Next) -> Response {
    let key = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    let Some(chat) = key.and_then(|key| app.hub.chat_of_key(key)) else {
        return ApiError(StatusCode::UNAUTHORIZED, "wrong or missing key".into()).into_response();
    };
    app.hub.touch();
    request.extensions_mut().insert(chat);
    next.run(request).await
}

/// Chats are the owner's own. A visitor is not even told that they exist.
fn may_see(role: Role, room: &str) -> bool {
    role == Role::Owner || !is_chat(room)
}

fn check_room(role: Role, room: &str) -> Api<()> {
    if may_see(role, room) {
        return Ok(());
    }
    Err(anyhow::anyhow!("a room name can only have letters, numbers, - and _").into())
}

pub fn query_value(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

async fn pass_on(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let Some(guest) = &app.guest else {
        return next.run(request).await;
    };
    // Someone else's invite to this computer is no ticket to the next one.
    if request.extensions().get() != Some(&Role::Owner) {
        return owner_only(Role::Guest).into_response();
    }
    match guest.forward(request).await {
        Ok(answer) => answer,
        Err(e) => ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct PingQuery {
    #[serde(default)]
    nonce: String,
}

/// Says nothing private: this one needs no secret. It proves that this hub
/// knows the key of whoever is asking.
async fn ping(State(app): State<Shared>, Query(q): Query<PingQuery>) -> Json<Value> {
    Json(json!({
        "app": "partyline",
        "version": env!("CARGO_PKG_VERSION"),
        "proof": app.hub.config().proof(&q.nonce),
    }))
}

async fn make_code(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    let code = crate::config::random_token();
    let mut codes = app.codes.lock().unwrap_or_else(|e| e.into_inner());
    codes.retain(|(_, made)| made.elapsed() < CODE_LIFE);
    codes.push((code.clone(), Instant::now()));
    Ok(Json(json!({ "code": code })))
}

#[derive(Deserialize)]
struct EnterBody {
    code: String,
}

/// Swaps a code for the key. Each code works once.
async fn enter(State(app): State<Shared>, Json(body): Json<EnterBody>) -> Api {
    let mut codes = app.codes.lock().unwrap_or_else(|e| e.into_inner());
    codes.retain(|(_, made)| made.elapsed() < CODE_LIFE);
    let found = codes
        .iter()
        .position(|(code, _)| same_secret(code.as_bytes(), body.code.as_bytes()));
    let Some(found) = found else {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "that code is no longer valid".into(),
        ));
    };
    codes.remove(found);
    Ok(Json(json!({ "key": app.hub.config().owner_token })))
}

fn agent_state(id: &str, agent: &AgentConfig) -> Value {
    let found = match agent.kind {
        AgentKind::Openai => agent.base_url.is_some(),
        kind => find_program(kind, agent.path.as_deref()).is_some(),
    };
    json!({
        "id": id,
        "label": agent.label,
        "kind": agent.kind,
        "enabled": agent.enabled,
        "found": found,
        "model": agent.model,
    })
}

async fn state(State(app): State<Shared>, Extension(role): Extension<Role>) -> Json<Value> {
    let config = app.hub.config();
    let agents: Vec<Value> = config
        .agents
        .iter()
        .map(|(id, agent)| agent_state(id, agent))
        .collect();
    let busy: Vec<Value> = app
        .hub
        .busy()
        .iter()
        .filter(|(room, _)| may_see(role, room))
        .map(|(room, agent)| json!({ "room": room, "agent": agent }))
        .collect();
    let chats = match role {
        Role::Owner => app.hub.chats(),
        Role::Guest => vec![],
    };
    let chats: Vec<Value> = chats
        .iter()
        .map(|chat| {
            let mut value = json!(chat);
            value["last"] = json!(app.hub.last_message(&chat.id));
            value
        })
        .collect();
    Json(json!({
        "chats": chats,
        "guest": role == Role::Guest,
        "human": config.human_name,
        "rooms": app.hub.rooms(),
        "agents": agents,
        "apps": app.hub.apps(),
        "busy": busy,
        "pipelines": config.pipelines,
        "runs": app.hub.runs(),
    }))
}

#[derive(Deserialize)]
struct MessagesQuery {
    room: String,
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

async fn messages(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Query(q): Query<MessagesQuery>,
) -> Api {
    check_room(role, &q.room)?;
    let limit = q.limit.unwrap_or(500).min(5000);
    Ok(Json(json!(app.hub.messages_after(&q.room, q.after, limit))))
}

#[derive(Deserialize)]
struct SendBody {
    room: String,
    text: String,
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    discuss: u32,
    /// The saved pipeline to run this message through.
    pipeline: Option<String>,
    /// What a person who joined from another computer calls themselves.
    name: Option<String>,
}

async fn send(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<SendBody>,
) -> Api {
    check_room(role, &body.room)?;
    let guest = role == Role::Guest;
    let from = if guest {
        // Nobody else can have a name with brackets in it, so a visitor can
        // never pass for the owner.
        let name = clean_name(body.name.as_deref().unwrap_or("Visitor"))?;
        format!("{name}{GUEST_MARK}")
    } else {
        app.hub.config().human_name
    };
    let (message, woken) = app.hub.post(NewMessage {
        room: body.room,
        from,
        kind: Kind::Human,
        via: Via::Window,
        text: body.text,
        session: None,
        to: body.to,
        reply_to: None,
        discuss: body.discuss,
        pipeline: body.pipeline,
        chat: None,
        guest,
    })?;
    Ok(Json(json!({ "message": message, "woken": woken })))
}

async fn events(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
) -> Sse<impl Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>> {
    use axum::response::sse::Event as Line;
    let events = app.hub.events.subscribe();
    let stream = futures::stream::unfold((events, true), move |(mut events, first)| async move {
        if first {
            return Some((
                Ok(Line::default().data(r#"{"type":"ready"}"#)),
                (events, false),
            ));
        }
        let data = loop {
            match events.recv().await {
                Ok(event) if event.room().is_some_and(|room| !may_see(role, room)) => {}
                Ok(event) => break serde_json::to_string(&event).unwrap_or_default(),
                // The window fell behind: "ready" makes it load everything again.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    break r#"{"type":"ready"}"#.into();
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        };
        Some((Ok(Line::default().data(data)), (events, false)))
    });
    let stream = stream.take_until(app.closing.clone().cancelled_owned());
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Deserialize)]
struct RoomBody {
    room: String,
}

#[derive(Deserialize)]
struct ChatBody {
    agent: String,
    /// The chat in the AI's own app to open.
    past: Option<PastBody>,
}

#[derive(Deserialize)]
struct PastBody {
    id: String,
    title: String,
}

async fn create_chat(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<ChatBody>,
) -> Api {
    owner_only(role)?;
    let (title, past) = match body.past {
        Some(past) => {
            past::check_id(&past.id)?;
            (past.title, Some(past.id))
        }
        None => (String::new(), None),
    };
    let chat = app.hub.create_chat(&body.agent, &title, past)?;
    Ok(Json(json!(chat)))
}

fn agent_config(app: &App, agent: &str) -> anyhow::Result<AgentConfig> {
    let config = app.hub.config();
    config
        .agents
        .get(agent)
        .cloned()
        .context("there is no such AI")
}

async fn past_chats(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path(agent): Path<String>,
) -> Api {
    owner_only(role)?;
    let list = past::list(&agent_config(&app, &agent)?).await?;
    app.hub.rename_originals(&agent, &list);
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct Known {
    /// The version that is on screen already.
    version: Option<String>,
}

async fn past_chat(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path((agent, id)): Path<(String, String)>,
    Query(known): Query<Known>,
) -> Api {
    owner_only(role)?;
    let config = agent_config(&app, &agent)?;
    let known = known.version.as_deref();
    Ok(Json(json!(past::read(&config, &id, known).await?)))
}

async fn create_room(State(app): State<Shared>, Json(body): Json<RoomBody>) -> Api {
    Ok(Json(json!({ "room": app.hub.create_room(&body.room)? })))
}

async fn delete_room(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path(room): Path<String>,
) -> Api {
    owner_only(role)?;
    app.hub.delete_room(&room)?;
    Ok(Json(json!({})))
}

async fn stop(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<RoomBody>,
) -> Api {
    check_room(role, &body.room)?;
    app.hub.stop(&body.room);
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct ContinueBody {
    room: String,
    after: u64,
}

async fn continue_run(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<ContinueBody>,
) -> Api {
    app.hub
        .continue_run(&body.room, body.after, role == Role::Guest)?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct PipelineBody {
    /// The name it had before, when an existing one is changed.
    replaces: Option<String>,
    pipeline: Pipeline,
}

async fn save_pipeline(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<PipelineBody>,
) -> Api {
    owner_only(role)?;
    let new = body.pipeline.clean()?;
    app.hub.update_config(|config| {
        for step in &new.steps {
            if !config.agents.contains_key(&step.agent) {
                anyhow::bail!("there is no AI called \"{}\"", step.agent);
            }
        }
        let old = body
            .replaces
            .as_ref()
            .and_then(|name| config.pipelines.iter().position(|p| p.is_called(name)));
        let same = config.pipelines.iter().position(|p| p.is_called(&new.name));
        if same.is_some() && same != old {
            anyhow::bail!("there is already a pipeline called \"{}\"", new.name);
        }
        match old {
            Some(at) => config.pipelines[at] = new.clone(),
            None if config.pipelines.len() >= MAX_PIPELINES => {
                anyhow::bail!("there are already {MAX_PIPELINES} pipelines")
            }
            None => config.pipelines.push(new.clone()),
        }
        Ok(())
    })?;
    Ok(Json(json!({ "name": new.name })))
}

async fn delete_pipeline(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path(name): Path<String>,
) -> Api {
    owner_only(role)?;
    app.hub.update_config(|config| {
        config.pipelines.retain(|p| !p.is_called(&name));
        Ok(())
    })?;
    Ok(Json(json!({})))
}

async fn op(
    State(app): State<Shared>,
    Extension(Computer(computer)): Extension<Computer>,
    Json(call): Json<ops::Call>,
) -> Api {
    tokio::select! {
        answer = ops::run(&app.hub, call, computer.as_deref()) => Ok(Json(answer?)),
        _ = app.closing.cancelled() => {
            Err(anyhow::anyhow!("the hub is restarting, please try again").into())
        }
    }
}

async fn local_info(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    let config = app.hub.config();
    let host = app.host.lock().await;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "human": config.human_name,
        "max_ai_turns": config.max_ai_turns,
        "sharing": host.is_some(),
        "joined": app.guest.as_ref().map(|g| g.host_name()),
        // Which rooms these are, so that the window does not mix them up.
        "hub": app.guest.as_ref().map(|g| g.host_id()),
        "computer": link::computer_name(),
        "agents": config.agents.iter().map(|(id, a)| agent_state(id, a)).collect::<Vec<_>>(),
        "settings_file": crate::config::config_path(),
    })))
}

#[derive(Deserialize)]
struct SettingsBody {
    human_name: Option<String>,
    max_ai_turns: Option<u32>,
    agent: Option<AgentBody>,
}

#[derive(Deserialize)]
struct AgentBody {
    id: String,
    enabled: Option<bool>,
    /// An empty text goes back to the AI's own default.
    model: Option<String>,
}

async fn settings(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<SettingsBody>,
) -> Api {
    owner_only(role)?;
    forget_programs();
    app.hub.update_config(|config| {
        if let Some(name) = &body.human_name {
            let name = clean_name(name)?;
            let lower = name.to_lowercase();
            if config.agents.contains_key(&lower) || lower == "partyline" {
                anyhow::bail!("the name \"{name}\" belongs to someone else in the room");
            }
            config.human_name = name;
        }
        if let Some(turns) = body.max_ai_turns {
            config.max_ai_turns = turns.min(50);
        }
        if let Some(change) = &body.agent {
            let agent = config
                .agents
                .get_mut(&change.id)
                .context("there is no such AI")?;
            if let Some(enabled) = change.enabled {
                agent.enabled = enabled;
            }
            if let Some(model) = &change.model {
                let model = model.trim();
                if agent.kind == AgentKind::Openai {
                    add::check_model(model)?;
                    if model.is_empty() {
                        anyhow::bail!("this one needs the name of a model");
                    }
                } else {
                    // It becomes part of a command line.
                    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.:/[]".contains(c);
                    if model.starts_with('-') || !model.chars().all(plain) || model.len() > 80 {
                        anyhow::bail!("that does not look like a model name");
                    }
                }
                agent.model = (!model.is_empty()).then(|| model.to_string());
            }
        }
        Ok(())
    })?;
    Ok(Json(json!({})))
}

/// The AIs that can be added.
async fn offers(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    let mut offers = add::offers(&app.hub.config()).await;
    let signing_in = app.signing_in.lock().unwrap_or_else(|e| e.into_inner());
    offers["problem"] = json!(signing_in.problem);
    offers["came_back"] = json!(signing_in.came_back);
    Ok(Json(offers))
}

async fn sign_in(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    not_joined(&app)?;
    let (state, secret, page) = add::sign_in(app.hub.config().port);
    let mut signing_in = app.signing_in.lock().unwrap_or_else(|e| e.into_inner());
    signing_in.problem = None;
    let open = &mut signing_in.open;
    open.retain(|(_, _, went)| went.elapsed() < SIGN_IN_LIFE);
    open.push((state, secret, Instant::now()));
    Ok(Json(json!({ "page": page })))
}

#[derive(Deserialize)]
struct SignedIn {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

/// Where the browser comes back to. Only whoever was sent there by this hub has
/// the right state, and it works once.
async fn signed_in(State(app): State<Shared>, Query(back): Query<SignedIn>) -> Response {
    let secret = {
        let mut signing_in = app.signing_in.lock().unwrap_or_else(|e| e.into_inner());
        let open = &mut signing_in.open;
        open.retain(|(_, _, went)| went.elapsed() < SIGN_IN_LIFE);
        let same = |(state, _, _): &(String, String, Instant)| {
            same_secret(state.as_bytes(), back.state.as_bytes())
        };
        let found = open.iter().position(same);
        found.map(|at| open.remove(at).1)
    };
    let mut worked = false;
    // Any web page can open this address, so a wrong state changes nothing.
    if let Some(secret) = secret {
        let answer = add::signed_in(&app.hub, &back.code, &secret).await;
        worked = answer.is_ok();
        let mut signing_in = app.signing_in.lock().unwrap_or_else(|e| e.into_inner());
        signing_in.came_back += 1;
        signing_in.problem = answer.err().map(|e| format!("{e:#}"));
    }
    let text = match worked {
        true => include_str!("../ui/signed-in.html"),
        false => include_str!("../ui/not-signed-in.html"),
    };
    page("text/html; charset=utf-8", text).await.into_response()
}

fn not_joined(app: &App) -> Api<()> {
    if app.guest.is_some() {
        return Err(anyhow::anyhow!("the AIs run on the other computer, so add it there").into());
    }
    Ok(())
}

async fn add_ai(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(wanted): Json<add::Wanted>,
) -> Api {
    owner_only(role)?;
    not_joined(&app)?;
    let added = add::add(&app.hub, wanted).await?;
    app.signing_in
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .problem = None;
    Ok(Json(added))
}

async fn ai_models(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path(id): Path<String>,
) -> Api {
    owner_only(role)?;
    Ok(Json(add::models(&app.hub.config(), &id).await?))
}

async fn remove_ai(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Path(id): Path<String>,
) -> Api {
    owner_only(role)?;
    add::remove(&app.hub, &id)?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct ConnectBody {
    remove: bool,
}

/// Adds Partyline to the AI apps on this computer, or takes it out.
async fn connect_apps(Extension(role): Extension<Role>, Json(body): Json<ConnectBody>) -> Api {
    owner_only(role)?;
    let results = tokio::task::spawn_blocking(move || connect::change_all(body.remove))
        .await
        .map_err(anyhow::Error::from)??;
    let results: Vec<Value> = results
        .into_iter()
        .map(|(app, problem)| json!({ "app": app, "problem": problem }))
        .collect();
    Ok(Json(json!({ "apps": results })))
}

#[derive(Deserialize)]
struct ShareBody {
    on: bool,
}

async fn share(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<ShareBody>,
) -> Api {
    owner_only(role)?;
    if app.guest.is_some() {
        return Err(anyhow::anyhow!("leave the other computer's hub first").into());
    }
    let mut host = app.host.lock().await;
    if !body.on {
        app.hub.update_config(|c| {
            c.share = false;
            Ok(())
        })?;
        if let Some(host) = host.take() {
            host.close().await;
        }
        return Ok(Json(json!({})));
    }
    if host.is_none() {
        *host = Some(Host::open(app.hub.clone()).await?);
        app.hub.update_config(|c| {
            c.share = true;
            Ok(())
        })?;
    }
    let invite = host
        .as_ref()
        .context("sharing did not start")?
        .invite(&app.hub.config())
        .await?;
    Ok(Json(json!({ "invite": invite })))
}

/// Makes every invite handed out so far useless and drops who used them.
async fn reset_invite(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    let config = app.hub.update_config(|c| {
        c.guest_token = crate::config::random_token();
        Ok(())
    })?;
    let mut host = app.host.lock().await;
    let Some(old) = host.take() else {
        return Ok(Json(json!({})));
    };
    old.close().await;
    let fresh = Host::open(app.hub.clone()).await?;
    let invite = fresh.invite(&config).await?;
    *host = Some(fresh);
    Ok(Json(json!({ "invite": invite })))
}

#[derive(Deserialize)]
struct JoinBody {
    code: String,
}

async fn join(
    State(app): State<Shared>,
    Extension(role): Extension<Role>,
    Json(body): Json<JoinBody>,
) -> Api {
    owner_only(role)?;
    let link = link::parse_invite(&body.code)?;
    let config = app.hub.config();
    if link.addr.id == config.secret_key()?.public() {
        return Err(anyhow::anyhow!("that is this computer's own invite").into());
    }
    link::test_invite(&config, &link).await?;
    let host_name = link.host_name.clone();
    app.hub.update_config(|c| {
        c.link = Some(link);
        c.share = false;
        Ok(())
    })?;
    let _ = app.next.send(Phase::Restart);
    Ok(Json(json!({ "joined": host_name })))
}

async fn leave(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    app.hub.update_config(|c| {
        c.link = None;
        Ok(())
    })?;
    let _ = app.next.send(Phase::Restart);
    Ok(Json(json!({})))
}

async fn quit(State(app): State<Shared>, Extension(role): Extension<Role>) -> Api {
    owner_only(role)?;
    let _ = app.next.send(Phase::Stop);
    Ok(Json(json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_read_without_their_port() {
        assert_eq!(host_of("127.0.0.1:7717"), "127.0.0.1");
        assert_eq!(host_of("[::1]:7717"), "::1");
        assert_eq!(host_of("localhost"), "localhost");
        assert!(!is_loopback(host_of("127.0.0.1.evil.com:7717")));
        assert!(!is_loopback(host_of("evil.com")));
    }

    #[test]
    fn query_values() {
        assert_eq!(query_value("as=x&key=abc", "key").as_deref(), Some("abc"));
        assert_eq!(query_value("monkey=1", "key"), None);
    }
}
