//! End-to-end tests for the ACP protocol v2 front-end.
//!
//! The harness wires [`run_v2_mode`] to in-memory pipes and speaks raw
//! newline-delimited JSON-RPC, which is exactly what a v2 client sends over
//! stdio. No model calls are made: these cover negotiation, the session
//! lifecycle and error codes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use agent_client_protocol as acp;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::V2Options;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Harness {
    /// Client -> agent transport.
    to_agent: tokio::io::DuplexStream,
    /// Agent -> client transport.
    from_agent: BufReader<tokio::io::DuplexStream>,
    next_id: u64,
    /// Notifications received while waiting for responses.
    pub notifications: Vec<Value>,
    _temp: tempfile::TempDir,
}

impl Harness {
    /// Start a v2 server whose first frame is `first` (as the production router
    /// does after peeking the `initialize` line).
    fn start(first: Value) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let (to_agent, agent_in) = tokio::io::duplex(256 * 1024);
        let (agent_out, from_agent) = tokio::io::duplex(256 * 1024);
        let mut first_frame = serde_json::to_vec(&first).expect("serialize first frame");
        first_frame.push(b'\n');

        let options = V2Options {
            enable_extensions: false,
            cli_provider: None,
            cli_model: None,
            trust_override: Some(false),
            default_project_trust: None,
            base_dir: Some(temp.path().to_path_buf()),
        };
        tokio::task::spawn_local(async move {
            let _ =
                super::run_v2_mode(BufReader::new(agent_in), agent_out, first_frame, options).await;
        });

        Self {
            to_agent,
            from_agent: BufReader::new(from_agent),
            next_id: 2,
            notifications: Vec::new(),
            _temp: temp,
        }
    }

    /// Read the response to the frame handed to [`Harness::start`].
    async fn handshake(&mut self) -> Value {
        self.next_frame().await
    }

    /// Start with an `initialize` handshake and return the negotiated result.
    async fn initialize(&mut self) -> Value {
        let response = self.handshake().await;
        assert!(
            response.get("error").is_none(),
            "initialize failed: {response}"
        );
        response["result"].clone()
    }

    async fn next_frame(&mut self) -> Value {
        let mut line = Vec::new();
        let read = tokio::time::timeout(TIMEOUT, self.from_agent.read_until(b'\n', &mut line))
            .await
            .expect("timed out waiting for a frame")
            .expect("read frame");
        assert!(read > 0, "agent closed the connection");
        serde_json::from_slice(&line).expect("frame is valid JSON")
    }

    /// Send a request and return its response frame (collecting notifications).
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut line = serde_json::to_vec(&frame).expect("serialize request");
        line.push(b'\n');
        tokio::time::timeout(TIMEOUT, self.to_agent.write_all(&line))
            .await
            .expect("timed out writing")
            .expect("write request");
        loop {
            let frame = self.next_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            assert!(
                frame.get("method").is_some(),
                "expected a notification, got: {frame}"
            );
            self.notifications.push(frame);
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        tokio::time::timeout(TIMEOUT, self.to_agent.write_all(bytes))
            .await
            .expect("timed out writing")
            .expect("write raw");
    }
}

fn initialize_frame(version: u16) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "info": { "name": "test-client", "version": "0.0.0" },
            "capabilities": {},
        },
    })
}

/// `initialize` negotiates v2 and advertises the v2 capability shape (object
/// support markers nested under `session`, required `info`).
#[tokio::test]
async fn initialize_negotiates_v2() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            let result = harness.initialize().await;

            assert_eq!(result["protocolVersion"], json!(2));
            assert_eq!(result["info"]["name"], json!("pi-coding-agent"));
            assert!(result["info"]["version"].is_string());
            assert_eq!(result["authMethods"], json!([]));
            // Object support markers, not v1 booleans.
            assert_eq!(
                result["capabilities"]["session"]["prompt"]["image"],
                json!({})
            );
            assert_eq!(
                result["capabilities"]["session"]["prompt"]["embeddedContext"],
                json!({})
            );
            assert_eq!(result["capabilities"]["session"]["mcp"]["stdio"], json!({}));
            // v1-only markers are gone.
            assert!(result["capabilities"].get("loadSession").is_none());
            assert!(result["capabilities"]["session"].get("list").is_none());
        })
        .await;
}

/// A client asking for v1 on a v2 connection gets the structured
/// `-32022` version-mismatch error.
#[tokio::test]
async fn initialize_rejects_v1() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(1));
            let response = harness.handshake().await;
            assert_eq!(response["error"]["code"], json!(-32022));
            assert_eq!(response["error"]["data"]["requested"], json!(1));
            assert_eq!(response["error"]["data"]["supported"], json!([2]));
        })
        .await;
}

/// Requests before initialization are rejected with `-32600`.
#[tokio::test]
async fn request_before_initialize_is_rejected() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/list",
                "params": {},
            }));
            let response = harness.handshake().await;
            assert_eq!(response["error"]["code"], json!(-32600));
        })
        .await;
}

/// `session/new` rejects a relative cwd with `-32602`.
#[tokio::test]
async fn session_new_rejects_relative_cwd() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let response = harness
                .request("session/new", json!({ "cwd": "relative/path" }))
                .await;
            assert_eq!(response["error"]["code"], json!(-32602));
        })
        .await;
}

/// `session/new` returns the session ID plus the current `configOptions` and
/// `availableCommands` (a setup response replaces the client's lists).
#[tokio::test]
async fn session_new_returns_setup_state() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let response = harness
                .request("session/new", json!({ "cwd": "/tmp" }))
                .await;
            assert!(
                response.get("error").is_none(),
                "session/new failed: {response}"
            );
            let result = &response["result"];
            assert!(result["sessionId"].is_string());

            let options = result["configOptions"].as_array().expect("configOptions");
            let ids: Vec<&str> = options
                .iter()
                .filter_map(|option| option["configId"].as_str())
                .collect();
            assert!(ids.contains(&"model"), "config options: {ids:?}");
            assert!(ids.contains(&"thought_level"), "config options: {ids:?}");
            for option in options {
                assert_eq!(option["type"], json!("select"));
                assert!(option.get("id").is_none(), "v2 renames id -> configId");
            }

            let commands = result["availableCommands"]
                .as_array()
                .expect("availableCommands");
            for command in commands {
                assert_eq!(command["type"], json!("command"));
                if let Some(input) = command.get("input").and_then(Value::as_object) {
                    assert_eq!(input.get("type"), Some(&json!("text")));
                }
            }
            let names: Vec<&str> = commands
                .iter()
                .filter_map(|command| command["name"].as_str())
                .collect();
            assert!(names.contains(&"compact"), "commands: {names:?}");
        })
        .await;
}

/// `session/list` returns the created session and rejects a malformed cursor.
#[tokio::test]
async fn session_list_returns_sessions() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let created = harness
                .request("session/new", json!({ "cwd": "/tmp" }))
                .await;
            let session_id = created["result"]["sessionId"].clone();

            let listed = harness
                .request("session/list", json!({ "cwd": "/tmp" }))
                .await;
            let sessions = listed["result"]["sessions"].as_array().expect("sessions");
            assert!(
                sessions
                    .iter()
                    .any(|session| session["sessionId"] == session_id),
                "created session missing from list: {sessions:?}"
            );

            let invalid = harness
                .request("session/list", json!({ "cursor": "not-a-cursor" }))
                .await;
            assert_eq!(invalid["error"]["code"], json!(-32602));
        })
        .await;
}

/// `session/set_config_option` uses `configId` + a required `type`
/// discriminator and returns the complete option list.
#[tokio::test]
async fn set_config_option_switches_thinking_level() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let created = harness
                .request("session/new", json!({ "cwd": "/tmp" }))
                .await;
            let session_id = created["result"]["sessionId"].clone();

            let response = harness
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "thought_level",
                        "type": "id",
                        "value": "high",
                    }),
                )
                .await;
            assert!(
                response.get("error").is_none(),
                "set_config_option: {response}"
            );
            let options = response["result"]["configOptions"]
                .as_array()
                .expect("configOptions");
            let thought = options
                .iter()
                .find(|option| option["configId"] == json!("thought_level"))
                .expect("thought_level option");
            assert_eq!(thought["currentValue"], json!("high"));
            assert!(
                harness.notifications.iter().any(|notification| {
                    notification["params"]["update"]["sessionUpdate"]
                        == json!("config_option_update")
                }),
                "config_option_update notification missing"
            );

            // `session/set_mode` was removed in v2.
            let removed = harness
                .request(
                    "session/set_mode",
                    json!({ "sessionId": session_id, "modeId": "high" }),
                )
                .await;
            assert_eq!(removed["error"]["code"], json!(-32601));

            // An unknown config option is invalid params.
            let unknown = harness
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "nope",
                        "type": "id",
                        "value": "x",
                    }),
                )
                .await;
            assert_eq!(unknown["error"]["code"], json!(-32602));
        })
        .await;
}

/// Unknown sessions answer `-32002` with `data.sessionId`, and
/// `session/close` is idempotent.
#[tokio::test]
async fn unknown_sessions_and_idempotent_close() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;

            let prompt = harness
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": "missing",
                        "prompt": [{ "type": "text", "text": "hi" }],
                    }),
                )
                .await;
            assert_eq!(prompt["error"]["code"], json!(-32002));
            assert_eq!(prompt["error"]["data"]["sessionId"], json!("missing"));

            let resume = harness
                .request(
                    "session/resume",
                    json!({ "sessionId": "missing", "cwd": "/tmp" }),
                )
                .await;
            assert_eq!(resume["error"]["code"], json!(-32002));

            let close = harness
                .request("session/close", json!({ "sessionId": "missing" }))
                .await;
            assert!(
                close.get("error").is_none(),
                "close must be idempotent: {close}"
            );
            assert_eq!(close["result"], json!({}));
        })
        .await;
}

/// Unsupported content blocks are rejected with `-32602` (the agent only
/// advertises `image` and `embeddedContext`).
#[tokio::test]
async fn prompt_rejects_unadvertised_content() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let created = harness
                .request("session/new", json!({ "cwd": "/tmp" }))
                .await;
            let session_id = created["result"]["sessionId"].clone();

            let response = harness
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": [{ "type": "audio", "data": "AAAA", "mimeType": "audio/mp3" }],
                    }),
                )
                .await;
            assert_eq!(response["error"]["code"], json!(-32602));
        })
        .await;
}

/// `session/resume` with `replayFrom: start` replays history, ends it with
/// `replay_complete`, then synchronizes current state before responding.
#[tokio::test]
async fn session_resume_replays_and_synchronizes_state() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;
            let created = harness
                .request("session/new", json!({ "cwd": "/tmp" }))
                .await;
            let session_id = created["result"]["sessionId"].clone();
            harness
                .request("session/close", json!({ "sessionId": session_id }))
                .await;
            harness.notifications.clear();

            let resumed = harness
                .request(
                    "session/resume",
                    json!({
                        "sessionId": session_id,
                        "cwd": "/tmp",
                        "replayFrom": { "type": "start" },
                    }),
                )
                .await;
            assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
            assert!(resumed["result"]["configOptions"].is_array());

            let updates: Vec<&Value> = harness
                .notifications
                .iter()
                .map(|notification| &notification["params"]["update"])
                .collect();
            let replay_complete = updates
                .iter()
                .position(|update| update["sessionUpdate"] == json!("replay_complete"))
                .expect("replay_complete marker");
            let idle = updates
                .iter()
                .position(|update| {
                    update["sessionUpdate"] == json!("state_update")
                        && update["state"] == json!("idle")
                })
                .expect("current state snapshot");
            assert!(
                replay_complete < idle,
                "replay_complete must precede the state snapshot"
            );

            // An unsupported cursor is invalid params, not a silent resume.
            let bad = harness
                .request(
                    "session/resume",
                    json!({
                        "sessionId": session_id,
                        "cwd": "/tmp",
                        "replayFrom": { "type": "_custom" },
                    }),
                )
                .await;
            assert_eq!(bad["error"]["code"], json!(-32602));
        })
        .await;
}

/// The v2 prompt response acknowledges insertion and completion is reported as
/// an idle `state_update` carrying the stop reason.
#[test]
fn prompt_completion_maps_stop_reasons() {
    use super::{prompt_completion, PromptOutcome};

    let (reason, error) =
        prompt_completion(&PromptOutcome::Completed(acp::StopReason::EndTurn), false);
    assert_eq!(reason, "end_turn");
    assert!(error.is_none());

    let (reason, _) =
        prompt_completion(&PromptOutcome::Completed(acp::StopReason::Cancelled), true);
    assert_eq!(reason, "cancelled", "session/cancel reports cancelled");

    let (reason, _) =
        prompt_completion(&PromptOutcome::Completed(acp::StopReason::MaxTokens), false);
    assert_eq!(reason, "max_tokens");

    let (reason, error) = prompt_completion(&PromptOutcome::Failed("boom".to_string()), false);
    assert_eq!(reason, "error");
    let error = error.expect("error stop reason carries an error object");
    assert_eq!(error["code"], json!(-32603));
    assert_eq!(error["message"], json!("boom"));

    // A dropped reply channel during close is a cancellation, otherwise an error.
    let (reason, error) = prompt_completion(&PromptOutcome::Dropped, true);
    assert_eq!(reason, "cancelled");
    assert!(error.is_none());
    let (reason, error) = prompt_completion(&PromptOutcome::Dropped, false);
    assert_eq!(reason, "error");
    assert!(error.is_some());
}

/// `initialize` is answered inline, so pipelined frames see the negotiated
/// version; a late `initialize` (after another request) is rejected.
#[tokio::test]
async fn pipelined_frames_and_late_initialize() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));

            let repeated = json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "initialize",
                "params": {
                    "protocolVersion": 2,
                    "info": { "name": "test-client", "version": "0.0.0" },
                    "capabilities": {},
                },
            });
            let new = json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "session/new",
                "params": { "cwd": "/tmp" },
            });
            let mut frames = serde_json::to_vec(&repeated).expect("serialize");
            frames.push(b'\n');
            frames.extend(serde_json::to_vec(&new).expect("serialize"));
            frames.push(b'\n');
            harness.send_raw(&frames).await;

            // id 0 (the frame handed to the router), the repeated initialize and
            // session/new — the handshake is complete before dispatch.
            for _ in 0..3 {
                let frame = harness.next_frame().await;
                assert!(
                    frame.get("error").is_none(),
                    "unexpected error frame: {frame}"
                );
            }

            let late = harness
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": 2,
                        "info": { "name": "test-client", "version": "0.0.0" },
                    }),
                )
                .await;
            assert_eq!(late["error"]["code"], json!(-32600));
        })
        .await;
}

/// Malformed frames get `-32600` / `-32700`; JSON-RPC batches are not used.
#[tokio::test]
async fn malformed_frames_are_rejected() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut harness = Harness::start(initialize_frame(2));
            harness.initialize().await;

            harness.send_raw(b"{not json}\n").await;
            let frame = harness.next_frame().await;
            assert_eq!(frame["error"]["code"], json!(-32700));

            harness
                .send_raw(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}]\n")
                .await;
            let frame = harness.next_frame().await;
            assert_eq!(frame["error"]["code"], json!(-32600));
        })
        .await;
}
