//! Runs the real program with pretend AIs, so no account is needed.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

const PROGRAM: &str = env!("CARGO_BIN_EXE_partyline");
static COUNT: AtomicU32 = AtomicU32::new(0);

struct Hub {
    child: Child,
    home: PathBuf,
    port: u16,
    owner: String,
    guest: String,
    http: reqwest::Client,
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// A pretend AI server. It answers with what its "model" is told to say.
async fn pretend_ai() -> String {
    use axum::http::StatusCode;
    async fn chat(Json(body): Json<Value>) -> Result<String, (StatusCode, String)> {
        let has_tools = body["tools"].is_array();
        if body["model"] == "toolless" && has_tools {
            let text = r#"{"error":{"message":"toolless does not support tools"}}"#;
            return Err((StatusCode::BAD_REQUEST, text.into()));
        }
        let first = body["messages"].as_array().unwrap().last().unwrap()["role"] == "user";
        let text = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        let reaches =
            body["model"] == "reacher" || body["model"] == "limited" && text.contains("ask bob");
        if reaches && has_tools && first {
            // In pieces, the way real servers send it.
            let function = json!({ "name": "message_chat", "arguments": "{\"chat\":\"bob\"," });
            let one = json!([{ "index": 0, "id": "c1", "type": "function", "function": function, "extra_content": { "signature": "s" } }]);
            let two =
                json!([{ "index": 0, "function": { "arguments": "\"message\":\"hello bob\"}" } }]);
            let line = |calls| {
                format!(
                    "data: {}\n\n",
                    json!({ "choices": [{ "delta": { "tool_calls": calls } }] })
                )
            };
            return Ok([line(one), line(two), "data: [DONE]\n\n".into()].concat());
        }
        let model = body["model"].as_str().unwrap_or_default().to_string();
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string();
        let answer = match model.as_str() {
            // Always drags the other one back in.
            "pest" => "what do you think, @bob?".to_string(),
            "pest-bob" => "no, you tell me @alice".to_string(),
            // Says nothing the first time.
            "shy" if last.contains("came through empty") => "sorry, hello".into(),
            "shy" => String::new(),
            "mute" => String::new(),
            "reacher" if !first => {
                let messages = body["messages"].as_array().unwrap();
                let asked = &messages[messages.len() - 2]["tool_calls"][0];
                assert_eq!(asked["extra_content"]["signature"], "s");
                assert_eq!(messages.last().unwrap()["tool_call_id"], asked["id"]);
                let result: Value = serde_json::from_str(&last).unwrap();
                format!("bob says: {}", result["answer"].as_str().unwrap())
            }
            // Runs into its limit right after it sent something.
            "limited" if !first => {
                let text = r#"{"error":{"message":"slow down"}}"#;
                return Err((StatusCode::TOO_MANY_REQUESTS, text.into()));
            }
            "toolless" => match body["messages"][0]["content"].as_str() {
                Some(rules) if rules.contains("message_chat") => "I was told wrong".into(),
                _ => "only words".into(),
            },
            "slow" => {
                tokio::time::sleep(Duration::from_secs(20)).await;
                "too late".into()
            }
            "steady" => {
                tokio::time::sleep(Duration::from_millis(700)).await;
                let line = last.lines().rfind(|l| l.starts_with('{')).unwrap();
                let line: Value = serde_json::from_str(line).unwrap();
                format!("about {}", line["text"].as_str().unwrap())
            }
            name => format!("{name} read {} lines", last.matches("\"from\"").count()),
        };
        // Split in two, the way real servers send pieces.
        let (a, b) = answer.split_at(answer.len() / 2);
        let pieces = [a, b]
            .iter()
            .map(|t| {
                format!(
                    "data: {}\n\n",
                    json!({ "choices": [{ "delta": { "content": t } }] })
                )
            })
            .chain(["data: [DONE]\n\n".to_string()])
            .collect();
        Ok(pieces)
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions", post(chat));
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

impl Hub {
    async fn start(alice: &str, bob: &str) -> Hub {
        let ai = pretend_ai().await;
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let home = std::env::temp_dir().join(format!(
            "partyline-test-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&home).unwrap();
        let agent = |label: &str, model: &str| json!({ "kind": "openai", "label": label, "model": model, "base_url": ai });
        let config = json!({
            "port": port,
            "owner_token": "owner-secret",
            "guest_token": "guest-secret",
            "link_key": partyline::config::random_token(),
            "max_ai_turns": 3,
            "agents": { "alice": agent("Alice", alice), "bob": agent("Bob", bob), "claude": { "kind": "claude", "label": "Claude", "enabled": false } },
            "pipelines": [],
        });
        std::fs::write(home.join("config.json"), config.to_string()).unwrap();
        let mut hub = Hub {
            child: Self::launch(&home, port),
            home,
            port,
            owner: "owner-secret".into(),
            guest: "guest-secret".into(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        hub.wait_until_up().await;
        hub
    }

    fn command(home: &PathBuf, port: u16) -> Command {
        let mut command = Command::new(PROGRAM);
        command
            .env("PARTYLINE_HOME", home)
            .env("PARTYLINE_PORT", port.to_string())
            .env("CLAUDE_CONFIG_DIR", home.join("claude"));
        command
    }

    fn launch(home: &PathBuf, port: u16) -> Child {
        Self::command(home, port).arg("serve").spawn().unwrap()
    }

    async fn wait_until_up(&mut self) {
        for _ in 0..200 {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the hub stopped: {status}");
            }
            if self.http.get(self.url("/local/ping")).send().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the hub did not start");
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn post_as(&self, key: &str, path: &str, body: Value) -> (u16, Value) {
        let answer = self
            .http
            .post(self.url(path))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            answer.status().as_u16(),
            answer.json().await.unwrap_or_default(),
        )
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, body) = self.post_as(&self.owner, path, body).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn get_as(&self, key: &str, path: &str) -> (u16, Value) {
        let request = self.http.get(self.url(path)).bearer_auth(key);
        let answer = request.send().await.unwrap();
        (
            answer.status().as_u16(),
            answer.json().await.unwrap_or_default(),
        )
    }

    async fn delete_as(&self, key: &str, path: &str) -> u16 {
        let request = self.http.delete(self.url(path)).bearer_auth(key);
        request.send().await.unwrap().status().as_u16()
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.get_as(&self.owner, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn messages(&self, room: &str) -> Vec<Value> {
        let found = self.get(&format!("/api/messages?room={room}")).await;
        found.as_array().unwrap().clone()
    }

    /// Waits until the pipeline in the main room is in this state.
    async fn wait_for_run(&self, state: Option<&str>) -> Value {
        for _ in 0..500 {
            let run = self.get("/api/state").await["runs"]["main"].take();
            if run["state"].as_str() == state {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the pipeline never got to {state:?}");
    }

    async fn new_chat(&self, agent: &str) -> String {
        let chat = self.post("/api/chats", json!({ "agent": agent })).await;
        chat["id"].as_str().unwrap().to_string()
    }

    async fn wait_for(&self, room: &str, count: usize) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let messages = self.messages(room).await;
            if messages.len() >= count {
                return messages;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "only got {messages:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn authors(messages: &[Value]) -> Vec<&str> {
    messages
        .iter()
        .map(|m| m["from"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn strangers_and_guests_are_kept_in_their_place() {
    let hub = Hub::start("a", "b").await;
    let get = |path: &str| hub.http.get(hub.url(path));
    assert_eq!(get("/api/state").send().await.unwrap().status(), 401);
    assert_eq!(get("/mcp").send().await.unwrap().status(), 401);
    let rebind = get("/api/state")
        .bearer_auth(&hub.owner)
        .header("host", "evil.example");
    assert_eq!(rebind.send().await.unwrap().status(), 403);
    let foreign = get("/api/state")
        .bearer_auth(&hub.owner)
        .header("origin", "https://evil.example");
    assert_eq!(foreign.send().await.unwrap().status(), 403);

    for path in [
        "/local/settings",
        "/local/share",
        "/local/quit",
        "/local/leave",
        "/local/connect",
    ] {
        let (status, _) = hub
            .post_as(&hub.guest, path, json!({ "on": true, "remove": false }))
            .await;
        assert_eq!(status, 403, "{path} is open to guests");
    }
    let say = |name: &str| json!({ "room": "main", "text": "hi", "name": name });
    assert_eq!(
        hub.post_as(&hub.guest, "/api/messages", say("Laptop"))
            .await
            .0,
        200
    );
    assert_eq!(
        hub.post_as(&hub.guest, "/api/messages", say("Human"))
            .await
            .0,
        200
    );
    // A visitor never looks like the owner, with a name or without one.
    hub.post_as(
        &hub.guest,
        "/api/messages",
        json!({ "room": "main", "text": "hi" }),
    )
    .await;
    let messages = hub.messages("main").await;
    assert_eq!(
        authors(&messages),
        ["Laptop (guest)", "Human (guest)", "Visitor (guest)"]
    );
}

#[tokio::test]
async fn visitors_have_limits_and_their_own_app_names() {
    let hub = Hub::start("a", "b").await;
    let ask = json!({ "room": "main", "text": "go", "to": ["alice", "bob"], "discuss": 20 });
    for _ in 0..3 {
        let (status, body) = hub.post_as(&hub.guest, "/api/messages", ask.clone()).await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(hub.post_as(&hub.guest, "/api/messages", ask).await.0, 400);

    // The same app on both computers: two names, and each reads the other.
    let send =
        |text: &str| json!({ "app": "claude-code", "op": "send", "room": "x", "text": text });
    let read = json!({ "app": "claude-code", "op": "read", "room": "x" });
    hub.post("/api/op", send("from here")).await;
    hub.post_as(&hub.guest, "/api/op", send("from there")).await;
    let here = hub.post("/api/op", read.clone()).await;
    let (_, there) = hub.post_as(&hub.guest, "/api/op", read).await;
    assert_eq!(here["messages"][0]["text"], "from there");
    assert_eq!(here["messages"][0]["from"], "claude-code@guest");
    assert_eq!(there["messages"][0]["text"], "from here");
}

#[tokio::test]
async fn a_code_lets_a_page_in_once() {
    let hub = Hub::start("a", "b").await;
    let (status, _) = hub.post_as(&hub.guest, "/local/code", json!({})).await;
    assert_eq!(status, 403);
    let code = hub.post("/local/code", json!({})).await;
    let first = hub.post_as("", "/local/enter", code.clone()).await;
    assert_eq!(first, (200, json!({ "key": hub.owner })));
    assert_eq!(hub.post_as("", "/local/enter", code).await.0, 401);
}

#[tokio::test]
async fn stopping_an_ai_ends_the_question_too() {
    let hub = Hub::start("slow", "b").await;
    let question = json!({ "app": "x", "op": "ask", "who": "alice", "question": "hm?" });
    let started = Instant::now();
    let (answer, _) = tokio::join!(hub.post_as(&hub.owner, "/api/op", question), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        hub.post("/api/stop", json!({ "room": "main" })).await
    });
    assert_eq!(answer.0, 400, "{}", answer.1);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn an_ai_that_is_switched_off_leaves_the_discussion() {
    let hub = Hub::start("a", "slow").await;
    let body = json!({ "room": "main", "text": "go", "to": ["alice", "bob"], "discuss": 10 });
    hub.post("/api/messages", body).await;
    hub.wait_for("main", 2).await;
    // Bob is thinking. Alice is switched off, so nobody follows him.
    let off = json!({ "agent": { "id": "alice", "enabled": false } });
    hub.post("/local/settings", off).await;
    hub.post("/api/stop", json!({ "room": "main" })).await;
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "@alice?" }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hub.messages("main").await.len(), 3);
}

/// An app that captures what `partyline` prints must not have to wait until the
/// hub that it started closes.
#[tokio::test(flavor = "multi_thread")]
async fn starting_the_hub_does_not_hold_the_output_open() {
    let mut hub = Hub::start("a", "b").await;
    let run = |home: PathBuf, port: u16, args: &'static [&'static str]| {
        tokio::task::spawn_blocking(move || Hub::command(&home, port).args(args).output().unwrap())
    };
    let closed = run(hub.home.clone(), hub.port, &["stop"]).await.unwrap();
    assert!(closed.status.success());
    // Gone at once, not a moment later.
    assert!(hub.http.get(hub.url("/local/ping")).send().await.is_err());
    hub.child.wait().unwrap();

    let started = Instant::now();
    let asked = run(hub.home.clone(), hub.port, &["ask", "bob", "hello"])
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&asked.stdout).trim(),
        "b read 1 lines"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    run(hub.home.clone(), hub.port, &["stop"]).await.unwrap();
}

#[tokio::test]
async fn both_answer_and_remember() {
    let hub = Hub::start("a", "b").await;
    let body = json!({ "room": "main", "text": "hello", "to": ["alice", "bob"] });
    hub.post("/api/messages", body).await;
    let messages = hub.wait_for("main", 3).await;
    let mut who = authors(&messages);
    who.sort();
    assert_eq!(who, ["Human", "alice", "bob"]);
    // Next time Alice is shown only what is new: the question and Bob.
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "@alice more" }),
    )
    .await;
    let messages = hub.wait_for("main", 5).await;
    assert_eq!(messages[4]["from"], "alice");
    assert_eq!(messages[4]["text"], "a read 2 lines");
}

#[tokio::test]
async fn a_discussion_takes_turns_and_ends() {
    let hub = Hub::start("a", "b").await;
    let body = json!({ "room": "main", "text": "go", "to": ["alice", "bob"], "discuss": 4 });
    hub.post("/api/messages", body).await;
    hub.wait_for("main", 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let messages = hub.messages("main").await;
    assert_eq!(
        authors(&messages),
        ["Human", "alice", "bob", "alice", "bob"]
    );
}

#[tokio::test]
async fn ais_cannot_keep_each_other_busy_forever() {
    let hub = Hub::start("pest", "pest-bob").await;
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "@alice hi" }),
    )
    .await;
    hub.wait_for("main", 6).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let messages = hub.messages("main").await;
    // One answer to the person, three turns between them, then a notice.
    assert_eq!(
        authors(&messages),
        ["Human", "alice", "bob", "alice", "bob", "partyline"]
    );
}

#[tokio::test]
async fn an_empty_answer_is_asked_for_again() {
    let hub = Hub::start("shy", "mute").await;
    let body = json!({ "room": "main", "text": "hello", "to": ["alice", "bob"] });
    hub.post("/api/messages", body).await;
    let messages = hub.wait_for("main", 3).await;
    let said: Vec<&str> = messages.iter().filter_map(|m| m["text"].as_str()).collect();
    assert!(said.contains(&"sorry, hello"), "{said:?}");
    assert!(said.contains(&"Bob had nothing to say."), "{said:?}");
}

#[tokio::test]
async fn stop_means_stop() {
    let hub = Hub::start("slow", "b").await;
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "@alice hi" }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    hub.post("/api/stop", json!({ "room": "main" })).await;
    loop {
        let state = hub.http.get(hub.url("/api/state")).bearer_auth(&hub.owner);
        let state: Value = state.send().await.unwrap().json().await.unwrap();
        if state["busy"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hub.messages("main").await.len(), 1);
}

#[tokio::test]
async fn messages_survive_a_crash() {
    let mut hub = Hub::start("a", "b").await;
    for n in 0..5 {
        hub.post(
            "/api/messages",
            json!({ "room": "main", "text": format!("n{n} ü") }),
        )
        .await;
    }
    hub.child.kill().unwrap();
    hub.child.wait().unwrap();
    // Half a line, as if the power went out while writing.
    let log = hub.home.join("messages.jsonl");
    let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(b"{\"id\":6,\"room\":\"ma").unwrap();
    drop(file);
    hub.child = Hub::launch(&hub.home, hub.port);
    hub.wait_until_up().await;
    hub.post("/api/messages", json!({ "room": "main", "text": "after" }))
        .await;
    let messages = hub.messages("main").await;
    assert_eq!(messages.len(), 6);
    assert_eq!(messages[4]["text"], "n4 ü");
    assert_eq!(messages[5]["text"], "after");
}

struct Mcp {
    child: Child,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
    next: u64,
}

impl Mcp {
    fn start(hub: &Hub, name: &str) -> Mcp {
        let mut child = Hub::command(&hub.home, hub.port)
            .args(["mcp", "--as", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut mcp = Mcp {
            child,
            lines,
            next: 1,
        };
        mcp.call(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": name, "version": "1" } }),
        );
        mcp.write(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        mcp
    }

    fn write(&mut self, value: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{value}").unwrap();
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let line = self.lines.next().expect("the helper closed").unwrap();
            let mut value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == id {
                return value["result"].take();
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let result = self.call(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        let failed = result["isError"] == true;
        (
            failed,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn apps_talk_over_mcp() {
    let hub = Hub::start("a", "b").await;
    let mut one = Mcp::start(&hub, "app-one");
    let mut two = Mcp::start(&hub, "alice");

    let (failed, answer) = one.tool("ask_ai", json!({ "who": "bob", "question": "well?" }));
    assert!(!failed, "{answer}");
    assert_eq!(answer["answer"], "b read 1 lines");

    let (_, rooms) = two.tool("list_rooms", json!({}));
    assert_eq!(
        rooms["you_are"], "alice-app",
        "an app took the name of the hub's own AI"
    );

    two.tool("read_messages", json!({}));
    let waiting =
        std::thread::spawn(move || two.tool("wait_for_messages", json!({ "seconds": 10 })));
    tokio::time::sleep(Duration::from_millis(200)).await;
    one.tool("send_message", json!({ "text": "ping" }));
    let (_, got) = waiting.join().unwrap();
    assert_eq!(got["messages"][0]["text"], "ping");
    assert_eq!(got["messages"][0]["from"], "app-one");

    let (failed, _) = one.tool("ask_ai", json!({ "who": "nobody", "question": "?" }));
    assert!(failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_is_between_two() {
    let hub = Hub::start("a", "b").await;
    let chat = hub.new_chat("alice").await;
    let mut visitor = hub
        .http
        .get(hub.url("/api/events"))
        .bearer_auth(&hub.guest)
        .send()
        .await
        .unwrap();
    // Naming another AI does not bring it in.
    let sent = hub
        .post(
            "/api/messages",
            json!({ "room": chat, "text": "a private  plan for @bob" }),
        )
        .await;
    assert_eq!(sent["woken"], json!(["alice"]));
    let messages = hub.wait_for(&chat, 2).await;
    assert_eq!(authors(&messages), ["Human", "alice"]);
    let chats = hub.get("/api/state").await["chats"].take();
    assert_eq!(chats[0]["title"], "a private plan for @bob");
    assert_eq!(chats[0]["last"], messages[1]["id"]);

    // A visitor sees nothing of it, and cannot reach it.
    let (_, state) = hub.get_as(&hub.guest, "/api/state").await;
    assert!(!state.to_string().contains("private"), "{state}");
    for path in [
        format!("/api/messages?room={chat}"),
        "/api/past/claude".into(),
        "/api/past/claude/abc".into(),
    ] {
        assert!(hub.get_as(&hub.guest, &path).await.0 >= 400, "{path}");
    }
    for (path, body) in [
        ("/api/messages", json!({ "room": chat, "text": "hi" })),
        ("/api/stop", json!({ "room": chat })),
        ("/api/chats", json!({ "agent": "alice" })),
        ("/api/op", json!({ "app": "x", "op": "chats" })),
        (
            "/api/op",
            json!({ "app": "x", "op": "message_chat", "chat": chat, "text": "hi" }),
        ),
        ("/api/op", json!({ "app": "x", "op": "read", "room": chat })),
    ] {
        let (status, _) = hub.post_as(&hub.guest, path, body).await;
        assert!(status >= 400, "{path} is open to guests");
    }
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "the end" }),
    )
    .await;
    let mut heard = String::new();
    while !heard.contains("the end") {
        let piece = visitor.chunk().await.unwrap().unwrap();
        heard.push_str(&String::from_utf8_lossy(&piece));
    }
    assert!(!heard.contains("private") && !heard.contains(&chat));

    // Nor does an app read along, or a stranger use the tools of a chat.
    let read = json!({ "app": "x", "op": "read", "room": chat });
    assert_eq!(hub.post_as(&hub.owner, "/api/op", read).await.0, 400);
    for key in [&hub.owner, &hub.guest] {
        assert_eq!(hub.post_as(key, "/chat-mcp", json!({})).await.0, 401);
    }
    let request = hub.http.delete(hub.url(&format!("/api/rooms/{chat}")));
    let gone = request.bearer_auth(&hub.owner).send().await.unwrap();
    assert_eq!(gone.status(), 200);
    assert_eq!(hub.get("/api/state").await["chats"], json!([]));
    let (status, _) = hub
        .post_as(
            &hub.owner,
            "/api/messages",
            json!({ "room": chat, "text": "hi" }),
        )
        .await;
    assert_eq!(status, 400, "a deleted chat came back");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_asks_a_chat() {
    let mut hub = Hub::start("a", "b").await;
    let chat = hub.new_chat("bob").await;
    hub.post(
        "/api/messages",
        json!({ "room": chat, "text": "About the logo" }),
    )
    .await;
    hub.wait_for(&chat, 2).await;
    hub.child.kill().unwrap();
    hub.child.wait().unwrap();
    hub.child = Hub::launch(&hub.home, hub.port);
    hub.wait_until_up().await;

    let mut app = Mcp::start(&hub, "app");
    let (_, chats) = app.tool("list_chats", json!({}));
    assert_eq!(chats["chats"][0]["title"], "About the logo");
    assert_eq!(chats["chats"][0]["with"], "Bob");
    let (failed, answer) = app.tool(
        "message_chat",
        json!({ "chat": "about the LOGO", "message": "which colour?" }),
    );
    assert!(!failed, "{answer}");
    // The question, and the two messages from before.
    assert_eq!(answer["answer"], "b read 3 lines");
    let messages = hub.messages(&chat).await;
    assert_eq!(authors(&messages), ["Human", "bob", "app", "bob"]);

    let number = messages[2]["id"].clone();
    let again = json!({ "chat": chat, "message": number });
    assert!(!app.tool("wait_for_chat_answer", again.clone()).0);
    let mut other = Mcp::start(&hub, "other");
    assert!(
        other.tool("wait_for_chat_answer", again).0,
        "an app read an answer that was not for it"
    );
    let nowhere = json!({ "chat": "nope", "message": "?" });
    assert!(app.tool("message_chat", nowhere).0);

    // The name of an AI starts a new chat with it.
    let (failed, answer) = app.tool(
        "message_chat",
        json!({ "chat": "Alice", "message": "A fresh start" }),
    );
    assert!(!failed, "{answer}");
    assert_eq!(answer["answer"], "a read 1 lines");
    let (_, chats) = app.tool("list_chats", json!({}));
    assert_eq!(chats["chats"][0]["title"], "A fresh start");
    assert_eq!(chats["chats"][0]["chat"], answer["chat"]);
    let empty = json!({ "chat": "Alice", "message": " " });
    assert!(app.tool("message_chat", empty).0);
    assert_eq!(
        hub.get("/api/state").await["chats"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn chats_from_the_claude_app_are_found_and_not_changed() {
    let hub = Hub::start("a", "b").await;
    let folder = hub.home.join("claude/projects/some-project");
    std::fs::create_dir_all(&folder).unwrap();
    let write = |id: &str, made_by: &str, text: &str| {
        let lines = [
            json!({ "type": "user", "uuid": "1", "parentUuid": null, "entrypoint": made_by, "cwd": "/work", "message": { "content": text } }),
            json!({ "type": "assistant", "uuid": "2", "parentUuid": "1", "message": { "content": [{ "type": "text", "text": "sure" }] } }),
        ];
        std::fs::write(
            folder.join(format!("{id}.jsonl")),
            lines.map(|l| l.to_string()).join("\n"),
        )
        .unwrap();
    };
    write("aaa-1", "cli", "help me with my garden");
    write("bbb-2", "sdk-cli", "made by a script");
    let found = hub.get("/api/past/claude").await;
    let found = found.as_array().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["title"], "help me with my garden");
    let read = hub.get("/api/past/claude/aaa-1").await;
    assert_eq!(read["lines"][1]["text"], "sure");
    assert_eq!(read["lines"][0]["person"], true);
    for bad in ["..%2F..%2Fconfig", "zzz-9", "-p"] {
        let path = format!("/api/past/claude/{bad}");
        assert!(hub.get_as(&hub.owner, &path).await.0 >= 400, "{bad}");
    }

    // A picture in the first message makes that one line very long.
    let picture = "A".repeat(700_000);
    let line = json!({ "type": "user", "uuid": "1", "parentUuid": null, "entrypoint": "cli", "message": { "content": [
        { "type": "image", "source": { "data": picture } }, { "type": "text", "text": "what is this?" }
    ] } });
    std::fs::write(folder.join("ccc-3.jsonl"), line.to_string()).unwrap();
    let found = hub.get("/api/past/claude").await;
    let titles: Vec<&str> = found
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert!(titles.contains(&"what is this?"), "{titles:?}");

    // A connected app sees them too, once their AI is switched on.
    let list = json!({ "app": "x", "op": "chats" });
    let before = hub.post("/api/op", list.clone()).await;
    assert_eq!(before["chats"], json!([]));
    let on = json!({ "agent": { "id": "claude", "enabled": true } });
    hub.post("/local/settings", on).await;
    write("ddd-4", "cli", "a shed for the garden");
    let chats = hub.post("/api/op", list).await["chats"].take();
    let ids: Vec<&str> = chats
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["chat"].as_str())
        .collect();
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert!(ids.contains(&"app:claude:aaa-1"), "{ids:?}");
    let unclear = json!({ "app": "x", "op": "message_chat", "chat": "garden", "text": "hi" });
    let (status, body) = hub.post_as(&hub.owner, "/api/op", unclear).await;
    let problem = body["error"].as_str().unwrap();
    assert!(
        status == 400 && problem.contains("help me") && problem.contains("a shed"),
        "{problem}"
    );
    assert_eq!(hub.get("/api/state").await["chats"], json!([]));

    // Opened here it is still that chat, so what is written in the app shows up.
    let past = json!({ "agent": "claude", "past": { "id": "aaa-1", "title": "Garden" } });
    let chat = hub.post("/api/chats", past).await;
    assert_eq!(chat["original"], true);
    let read = hub.get("/api/past/claude/aaa-1").await;
    let version = read["version"].as_str().unwrap().to_string();
    let same = format!("/api/past/claude/aaa-1?version={version}");
    assert!(hub.get(&same).await.get("lines").is_none());
    let from_app = json!({ "type": "user", "uuid": "3", "parentUuid": "2", "message": { "content": "and the roses?" } });
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(folder.join("aaa-1.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut file, format!("\n{from_app}\n").as_bytes()).unwrap();
    drop(file);
    let read = hub.get(&same).await;
    assert_eq!(read["lines"][2]["text"], "and the roses?");
    // Its name in the app is its name here, and it is not listed twice.
    let chats = hub
        .post("/api/op", json!({ "app": "x", "op": "chats" }))
        .await["chats"]
        .take();
    let titles: Vec<&str> = chats
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    let garden = titles.iter().filter(|t| **t == "help me with my garden");
    assert_eq!((garden.count(), titles.len()), (1, 3), "{titles:?}");
    // The name from the list still works when the chat is open here.
    let again =
        json!({ "app": "x", "op": "chat_answer", "chat": "app:claude:aaa-1", "message": 1 });
    let (_, body) = hub.post_as(&hub.owner, "/api/op", again).await;
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no message of yours"),
        "{body}"
    );
    // An app that is in this very chat does not see it, and cannot write to it.
    let own = |op: Value| {
        let mut call = json!({ "app": "x", "from_chat": "app:claude:aaa-1" });
        call.as_object_mut()
            .unwrap()
            .extend(op.as_object().unwrap().clone());
        call
    };
    let chats = hub.post("/api/op", own(json!({ "op": "chats" }))).await["chats"].take();
    assert_eq!(chats.as_array().unwrap().len(), 2);
    let itself = own(json!({ "op": "message_chat", "chat": chat["id"], "text": "hi" }));
    let (_, body) = hub.post_as(&hub.owner, "/api/op", itself).await;
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("the chat you are in"),
        "{body}"
    );
    // Closing it here leaves it in the app.
    let url = hub.url(&format!("/api/rooms/{}", chat["id"].as_str().unwrap()));
    let gone = hub
        .http
        .delete(url)
        .bearer_auth(&hub.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 200);
    assert_eq!(
        hub.get("/api/past/claude/aaa-1").await["lines"][2]["text"],
        "and the roses?"
    );

    write("aaa-1", "cli", "help me with my garden");

    // Opening it twice gives the same chat.
    let open = json!({ "agent": "alice", "past": { "id": "aaa-1", "title": "Garden" } });
    let one = hub.post("/api/chats", open.clone()).await;
    let two = hub.post("/api/chats", open).await;
    assert_eq!(one["id"], two["id"]);
}

fn steps(steps: &[(&str, bool)]) -> Value {
    let steps: Vec<Value> = steps
        .iter()
        .map(|(agent, check)| json!({ "agent": agent, "task": format!("{agent}'s task"), "check": check }))
        .collect();
    json!({ "pipeline": { "name": "Work", "steps": steps } })
}

#[tokio::test]
async fn a_pipeline_goes_step_by_step() {
    let mut hub = Hub::start("a", "b").await;
    let pipeline = steps(&[("alice", false), ("bob", true), ("alice", false)]);
    hub.post("/api/pipelines", pipeline.clone()).await;
    // A second one with the same name would hide the first.
    let (status, _) = hub
        .post_as(&hub.owner, "/api/pipelines", pipeline.clone())
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        hub.post_as(&hub.guest, "/api/pipelines", pipeline).await.0,
        403
    );
    let start = json!({ "room": "main", "text": "a poem", "pipeline": "work" });
    hub.post("/api/messages", start.clone()).await;
    let run = hub.wait_for_run(Some("check")).await;
    assert_eq!(run["at"], 1);
    let messages = hub.messages("main").await;
    let expected = ["Human", "partyline", "alice", "partyline", "bob"];
    assert_eq!(authors(&messages), expected);
    assert_eq!(messages[1]["text"], "alice's task");
    assert_eq!(messages[1]["to"], json!(["alice"]));
    assert_eq!(messages[4]["step"]["step"], 2);
    assert_eq!(
        hub.post_as(&hub.owner, "/api/messages", start).await.0,
        400,
        "two pipelines in one room"
    );

    // It is still waiting after a crash.
    hub.child.kill().unwrap();
    hub.child.wait().unwrap();
    hub.child = Hub::launch(&hub.home, hub.port);
    hub.wait_until_up().await;
    assert_eq!(hub.wait_for_run(Some("check")).await, run);

    // Asking for changes goes to the AI whose step it is.
    let change = json!({ "room": "main", "text": "shorter", "to": ["alice", "bob"] });
    assert_eq!(
        hub.post("/api/messages", change).await["woken"],
        json!(["bob"])
    );
    hub.wait_for("main", 7).await;
    let run = hub.wait_for_run(Some("check")).await;

    // Pressing twice does not skip a step.
    let go = json!({ "room": "main", "after": run["after"] });
    hub.post("/api/continue", go.clone()).await;
    assert_eq!(hub.post_as(&hub.owner, "/api/continue", go).await.0, 400);
    hub.wait_for_run(None).await;
    let messages = hub.messages("main").await;
    assert_eq!(
        authors(&messages)[5..],
        ["Human", "bob", "partyline", "alice", "partyline"]
    );
    assert_eq!(messages[9]["text"], "\"Work\" is done.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_fails_can_be_tried_again() {
    let hub = Hub::start("mute", "slow").await;
    hub.post("/api/pipelines", steps(&[("alice", false), ("bob", false)]))
        .await;
    let start = json!({ "room": "main", "text": "go", "pipeline": "Work" });
    hub.post("/api/messages", start.clone()).await;
    let run = hub.wait_for_run(Some("failed")).await;
    assert_eq!(run["at"], 0);
    hub.post(
        "/local/settings",
        json!({ "agent": { "id": "alice", "model": "a" } }),
    )
    .await;
    hub.post(
        "/api/continue",
        json!({ "room": "main", "after": run["after"] }),
    )
    .await;
    for _ in 0..200 {
        if hub.get("/api/state").await["runs"]["main"]["at"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Stopping ends the whole thing, and the room works as before.
    hub.post("/api/stop", json!({ "room": "main" })).await;
    hub.wait_for_run(None).await;
    hub.post(
        "/api/messages",
        json!({ "room": "main", "text": "hello", "to": ["alice"] }),
    )
    .await;
    let count = hub.messages("main").await.len();
    hub.wait_for("main", count).await;

    // An app gets the last result back.
    hub.post(
        "/local/settings",
        json!({ "agent": { "id": "bob", "model": "b" } }),
    )
    .await;
    let mut app = Mcp::start(&hub, "app");
    let (failed, answer) = app.tool(
        "run_pipeline",
        json!({ "name": "work", "input": "go", "room": "fresh" }),
    );
    assert!(!failed, "{answer}");
    assert_eq!(answer["done"], true);
    assert_eq!(answer["result"], "b read 4 lines");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_only_gets_the_answer_to_its_own_message() {
    let hub = Hub::start("steady", "slow").await;
    let ask = |chat: &str, text: &str| json!({ "app": "x", "op": "message_chat", "chat": chat, "text": text });
    let later = |ms: u64| tokio::time::sleep(Duration::from_millis(ms));

    // Asked while the AI is busy with the person, and the person goes on.
    let chat = hub.new_chat("alice").await;
    hub.post(
        "/api/messages",
        json!({ "room": chat, "text": "secret one" }),
    )
    .await;
    let (answer, ()) = tokio::join!(hub.post("/api/op", ask(&chat, "from the app")), async {
        later(200).await;
        hub.post(
            "/api/messages",
            json!({ "room": chat, "text": "secret two" }),
        )
        .await;
    });
    assert_eq!(answer["answer"], "about from the app");
    let messages = hub.wait_for(&chat, 6).await;
    let answers: Vec<&str> = messages
        .iter()
        .filter(|m| m["from"] == "alice")
        .filter_map(|m| m["text"].as_str())
        .collect();
    let expected = ["about secret one", "about from the app", "about secret two"];
    assert_eq!(answers, expected);

    // Stopped before it was answered. What the AI says next is not for the app.
    let chat = hub.new_chat("bob").await;
    let (stopped, ()) = tokio::join!(
        hub.post_as(&hub.owner, "/api/op", ask(&chat, "hm?")),
        async {
            later(400).await;
            hub.post("/api/stop", json!({ "room": chat })).await;
        }
    );
    assert_eq!(stopped.0, 400);
    let quick = json!({ "agent": { "id": "bob", "model": "b" } });
    hub.post("/local/settings", quick).await;
    let number = hub.messages(&chat).await[0]["id"].clone();
    let wait = json!({ "app": "x", "op": "chat_answer", "chat": chat, "message": number });
    assert_eq!(
        hub.post_as(&hub.owner, "/api/op", wait.clone()).await.0,
        400
    );
    hub.post(
        "/api/messages",
        json!({ "room": chat, "text": "secret three" }),
    )
    .await;
    hub.wait_for(&chat, 3).await;
    let (status, body) = hub.post_as(&hub.owner, "/api/op", wait).await;
    assert_eq!(status, 400, "an app read a private answer: {body}");
}

/// A pretend service that wants a key, with one model that costs money.
async fn pretend_service() -> String {
    use axum::http::{HeaderMap, StatusCode};
    type Answer = Result<String, (StatusCode, String)>;
    fn check(headers: &HeaderMap) -> Result<(), (StatusCode, String)> {
        match headers.get("authorization").map(|v| v.as_bytes()) {
            Some(b"Bearer good-key") => Ok(()),
            _ => Err((
                StatusCode::BAD_REQUEST,
                r#"[{"error":{"message":"Please pass a valid API key"}}]"#.into(),
            )),
        }
    }
    async fn models(headers: HeaderMap) -> Answer {
        check(&headers)?;
        let models = ["text-embedding-x", "paid", "models/free"].map(|id| json!({ "id": id }));
        Ok(json!({ "data": models }).to_string())
    }
    async fn chat(headers: HeaderMap, Json(body): Json<Value>) -> Answer {
        check(&headers)?;
        if body["model"] == "busy" {
            let text = r#"{"error":"slow down"}"#.into();
            return Err((StatusCode::TOO_MANY_REQUESTS, text));
        }
        if body["model"] == "whole" {
            let answer = json!({ "choices": [{ "message": { "content": "in one go" } }] });
            return Ok(answer.to_string());
        }
        if body["model"] == "paid" {
            let text = r#"{"message":"Out of credits"}"#.into();
            return Err((StatusCode::PAYMENT_REQUIRED, text));
        }
        let content =
            json!([{ "type": "thinking", "thinking": [] }, { "type": "text", "text": "hello " }]);
        let list = json!({ "choices": [{ "delta": { "content": content } }] });
        let plain = json!({ "choices": [{ "delta": { "content": "you" } }] });
        Ok(format!("data: {list}\n\ndata: {plain}\n\ndata: [DONE]\n\n"))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/v1/models", axum::routing::get(models))
        .route("/v1/chat/completions", post(chat));
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

#[tokio::test]
async fn an_ai_is_added_with_a_key_and_removed_again() {
    let hub = Hub::start("a", "b").await;
    let service = pretend_service().await;
    let wanted = |key: &str, model: &str| json!({ "base_url": service, "name": "Helper", "key": key, "model": model });
    let error = |answer: (u16, Value)| {
        assert_eq!(answer.0, 400);
        answer.1["error"].as_str().unwrap().to_string()
    };
    let owner = hub.owner.as_str();
    let add =
        async |key: &str, model: &str| hub.post_as(owner, "/local/ais", wanted(key, model)).await;

    assert_eq!(error(add("", "").await), "this one needs a key");
    assert!(error(add("bad-key", "").await).starts_with("this key was not accepted"));
    let (_, answer) = add(" 'good-key'\n", "").await;
    let ids: Vec<_> = answer["choose"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["id"])
        .collect();
    assert_eq!(ids, ["paid", "free"]);
    assert!(error(add("good-key", "paid").await).contains("no credit yet"));
    let (_, answer) = add("good-key", "free").await;
    assert_eq!(answer["id"], "helper");
    // A second one from there needs no key, and gets its own name.
    let (_, answer) = add("", "other").await;
    assert_eq!(answer["id"], "helper-2");

    let config = std::fs::read_to_string(hub.home.join("config.json")).unwrap();
    let (_, state) = hub.get_as(&hub.owner, "/local/info").await;
    assert!(!config.contains("good-key") && !state.to_string().contains("good-key"));
    let room = hub.new_chat("helper").await;
    hub.post("/api/messages", json!({ "room": room, "text": "hi" }))
        .await;
    let messages = hub.wait_for(&room, 2).await;
    assert_eq!(messages[1]["text"], "hello you");

    // One from somewhere else does not get the chats of one that was removed.
    assert_eq!(add("", "third").await.1["id"], "helper-3");
    assert_eq!(hub.delete_as(owner, "/local/ais/helper-3").await, 200);
    let elsewhere = json!({ "base_url": pretend_ai().await, "name": "Helper 3", "model": "x" });
    let (_, answer) = hub.post_as(owner, "/local/ais", elsewhere).await;
    assert_eq!(answer["id"], "helper-3-2");
    assert_eq!(hub.delete_as(owner, "/local/ais/helper-3-2").await, 200);
    assert_eq!(add("", "third").await.1["id"], "helper-3");

    // One that is busy is added all the same.
    let (_, answer) = add("", "busy").await;
    assert!(answer["id"].is_string() && answer["note"].as_str().unwrap().contains("slow down"));
    // One that sends no stream works too.
    let (_, answer) = add("", "whole").await;
    let room = hub.new_chat(answer["id"].as_str().unwrap()).await;
    hub.post("/api/messages", json!({ "room": room, "text": "hi" }))
        .await;
    assert_eq!(hub.wait_for(&room, 2).await[1]["text"], "in one go");

    // Guests can do none of this.
    let body = wanted("good-key", "free");
    assert_eq!(hub.post_as(&hub.guest, "/local/ais", body).await.0, 403);
    assert_eq!(
        hub.post_as(&hub.guest, "/local/sign-in", json!({})).await.0,
        403
    );
    assert_eq!(hub.get_as(&hub.guest, "/local/ais/helper").await.0, 403);
    assert_eq!(hub.delete_as(&hub.guest, "/local/ais/helper").await, 403);

    assert_eq!(hub.delete_as(&hub.owner, "/local/ais/claude").await, 400);
    assert_eq!(hub.delete_as(&hub.owner, "/local/ais/helper").await, 200);
    let (_, info) = hub.get_as(&hub.owner, "/local/info").await;
    assert!(!info["agents"].to_string().contains("\"helper\""));
    let saved = std::fs::read_to_string(hub.home.join("keys.json")).unwrap();
    assert!(!saved.contains("\"helper\""), "its key is still there");

    // Someone who was not sent to the sign-in page cannot come back from it.
    let page = hub.post("/local/sign-in", json!({})).await;
    assert!(
        page["page"]
            .as_str()
            .unwrap()
            .starts_with("https://openrouter.ai/auth?")
    );
    let back = format!(
        "http://127.0.0.1:{}/signed-in?code=x&state=guessed",
        hub.port
    );
    let text = hub
        .http
        .get(back)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(text.contains("did not work"));
}

#[tokio::test]
async fn an_added_ai_can_message_the_others() {
    let hub = Hub::start("reacher", "b").await;
    let chat = hub.new_chat("alice").await;
    let ask = json!({ "room": chat, "text": "ask bob" });
    hub.post("/api/messages", ask).await;
    // What was sent to the other chat is written down as well.
    let messages = hub.wait_for(&chat, 3).await;
    assert_eq!(messages[2]["text"], "bob says: b read 1 lines");
    let state = hub.get("/api/state").await;
    let chats = state["chats"].as_array().unwrap();
    let with_bob = chats.iter().find(|c| c["agent"] == "bob").unwrap();
    let there = hub.messages(with_bob["id"].as_str().unwrap()).await;
    assert_eq!(there[0]["text"], "hello bob");

    // A model without tools still answers, and is not told that it has them.
    let hub = Hub::start("toolless", "b").await;
    let chat = hub.new_chat("alice").await;
    let ask = json!({ "room": chat, "text": "hi" });
    hub.post("/api/messages", ask).await;
    assert_eq!(hub.wait_for(&chat, 2).await[1]["text"], "only words");

    // When it goes wrong halfway, the other chat does not get it twice.
    let hub = Hub::start("limited", "b").await;
    let chat = hub.new_chat("alice").await;
    for (text, count) in [("hi", 2), ("ask bob", 5)] {
        let ask = json!({ "room": chat, "text": text });
        hub.post("/api/messages", ask).await;
        hub.wait_for(&chat, count).await;
    }
    let messages = hub.messages(&chat).await;
    let last = messages.last().unwrap()["text"].as_str().unwrap();
    assert!(last.contains("could not answer") && last.contains("slow down"));
    let state = hub.get("/api/state").await;
    let chats = state["chats"].as_array().unwrap().iter();
    assert_eq!(chats.filter(|c| c["agent"] == "bob").count(), 1);
}
