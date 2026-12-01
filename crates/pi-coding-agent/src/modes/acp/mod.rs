//! ACP (Agent Client Protocol) mode — lets ACP clients (Zed, JetBrains,
//! ACP VSCode extensions, …) drive pi-coding-agent directly over stdio.
//!
//! Run with `pi-rs --acp` and register in the editor, e.g. in Zed:
//!
//! ```json
//! "agent_servers": {
//!   "pi-rs": { "type": "custom", "command": "pi-rs", "args": ["--acp"], "env": {} }
//! }
//! ```

pub mod agent;
pub mod session;
pub mod slash_commands;
pub mod translate;
pub mod v2;

use std::sync::Arc;

use agent_client_protocol as acp;
use agent_client_protocol::Client as _;
use futures::future::LocalBoxFuture;
use tokio::io::{AsyncBufReadExt, AsyncRead};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use self::agent::PiAcpAgent;

/// Protocol versions this agent can serve.
const V2_MIN_VERSION: u16 = 2;

/// Run the ACP server: speak ACP JSON-RPC over stdin/stdout until the
/// client disconnects.
///
/// The protocol version is negotiated per connection: ACP requires the client
/// to send `initialize` first, so the first frame decides whether this process
/// serves stable protocol **v1** (through the upstream `agent-client-protocol`
/// SDK) or preview protocol **v2** (through [`v2`]). Both share the same
/// session layer, so a client can use either version against the same binary.
///
/// `enable_extensions` 对应 CLI `--no-extensions`：为 true 时新会话注册内置
/// Rust 扩展（subagent/web_search）。
pub async fn run_acp_mode(
    enable_extensions: bool,
    cli_provider: Option<String>,
    cli_model: Option<String>,
    trust_override: Option<bool>,
    default_project_trust: Option<crate::core::project_trust::DefaultProjectTrust>,
) -> i32 {
    let local_set = tokio::task::LocalSet::new();
    local_set
        .run_until(async move {
            // ACP frames are newline-delimited JSON. Read the first frame to
            // decide which protocol version serves this connection; the
            // `BufReader` keeps any further buffered bytes for the chosen path.
            let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
            let mut first = Vec::new();
            match stdin.read_until(b'\n', &mut first).await {
                // The client closed the connection without initializing.
                Ok(0) => return 0,
                Ok(_) => {}
                Err(_) => return 1,
            }

            serve(
                stdin,
                tokio::io::stdout(),
                first,
                AcpOptions {
                    enable_extensions,
                    cli_provider,
                    cli_model,
                    trust_override,
                    default_project_trust,
                    base_dir: None,
                },
            )
            .await
        })
        .await
}

/// Options shared by both protocol front-ends.
struct AcpOptions {
    enable_extensions: bool,
    cli_provider: Option<String>,
    cli_model: Option<String>,
    trust_override: Option<bool>,
    default_project_trust: Option<crate::core::project_trust::DefaultProjectTrust>,
    /// Session storage root; `None` uses the real agent directory.
    base_dir: Option<std::path::PathBuf>,
}

/// Route one negotiated connection to the implementation for its protocol
/// version.
///
/// `first_frame` is the already-read `initialize` frame; it is handed to the
/// chosen implementation unchanged, followed by the rest of `reader`.
async fn serve<R, W>(reader: R, writer: W, first_frame: Vec<u8>, options: AcpOptions) -> i32
where
    R: AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + 'static,
{
    if peek_protocol_version(&first_frame) >= V2_MIN_VERSION {
        let v2_options = v2::V2Options {
            enable_extensions: options.enable_extensions,
            cli_provider: options.cli_provider,
            cli_model: options.cli_model,
            trust_override: options.trust_override,
            default_project_trust: options.default_project_trust,
            base_dir: options.base_dir,
        };
        return v2::run_v2_mode(reader, writer, first_frame, v2_options).await;
    }
    run_v1_mode(reader, writer, first_frame, options).await
}

/// Serve stable ACP protocol v1 through the upstream SDK.
async fn run_v1_mode<R, W>(reader: R, writer: W, first_frame: Vec<u8>, options: AcpOptions) -> i32
where
    R: AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let outgoing = writer.compat_write();
    let incoming = PrefixedReader::new(first_frame, reader).compat();

    let (notif_tx, mut notif_rx) =
        mpsc::unbounded_channel::<(acp::SessionNotification, oneshot::Sender<()>)>();

    let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
        tokio::task::spawn_local(fut);
    });
    let spawn_for_agent = spawn.clone();

    let agent = match options.base_dir {
        Some(base_dir) => PiAcpAgent::with_base_dir(notif_tx, spawn_for_agent, base_dir),
        None => PiAcpAgent::new(notif_tx, spawn_for_agent),
    }
    .with_extensions(options.enable_extensions)
    .with_model(options.cli_provider, options.cli_model)
    .with_trust(options.trust_override, options.default_project_trust);
    let (conn, handle_io) = acp::AgentSideConnection::new(agent, outgoing, incoming, move |fut| {
        spawn(fut);
    });

    // Forward session notifications from session tasks to the client.
    tokio::task::spawn_local(async move {
        while let Some((notification, ack)) = notif_rx.recv().await {
            let _result = conn.session_notification(notification).await;
            let _ = ack.send(());
        }
    });

    let io_result = handle_io.await;
    // Kill any background processes left running by bash commands
    // (matching TS interactive-mode shutdown / signal handlers which
    // call `killTrackedDetachedChildren()`).
    crate::utils::shell::kill_tracked_detached_children();
    match io_result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[pi] ACP connection error: {e}");
            1
        }
    }
}

/// The protocol version the client requested in its `initialize` frame.
///
/// Unparsable frames and missing versions fall back to v1, which keeps the
/// existing v1 fallback-to-latest behaviour (the SDK then answers the frame).
fn peek_protocol_version(frame: &[u8]) -> u16 {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(frame) else {
        return 1;
    };
    value
        .get("params")
        .and_then(|params| params.get("protocolVersion"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u16::try_from(version).ok())
        .unwrap_or(1)
}

/// An [`AsyncRead`] that yields an already-consumed prefix before delegating to
/// the underlying stream (used to replay the peeked `initialize` frame).
struct PrefixedReader<R> {
    prefix: Vec<u8>,
    offset: usize,
    inner: R,
}

impl<R> PrefixedReader<R> {
    fn new(prefix: Vec<u8>, inner: R) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixedReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.offset < this.prefix.len() {
            let remaining = this.prefix.len() - this.offset;
            let len = remaining.min(buf.remaining());
            let start = this.offset;
            let end = start + len;
            buf.put_slice(&this.prefix[start..end]);
            this.offset = end;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use agent_client_protocol::Agent as _;
    use tokio::io::duplex;
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    /// Minimal ACP client for tests — only receives session notifications.
    struct TestClient;

    #[async_trait::async_trait(?Send)]
    impl acp::Client for TestClient {
        async fn request_permission(
            &self,
            _args: acp::RequestPermissionRequest,
        ) -> acp::Result<acp::RequestPermissionResponse> {
            Err(acp::Error::method_not_found())
        }
        async fn session_notification(&self, _args: acp::SessionNotification) -> acp::Result<()> {
            Ok(())
        }
    }

    /// A client that records every session notification it receives.
    #[derive(Default)]
    struct RecordingClient {
        notifications: std::sync::Arc<std::sync::Mutex<Vec<acp::SessionNotification>>>,
    }

    #[async_trait::async_trait(?Send)]
    impl acp::Client for RecordingClient {
        async fn request_permission(
            &self,
            _args: acp::RequestPermissionRequest,
        ) -> acp::Result<acp::RequestPermissionResponse> {
            Err(acp::Error::method_not_found())
        }
        async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
            self.notifications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(args);
            Ok(())
        }
    }

    /// Wire a `PiAcpAgent` to a client-side connection over in-memory pipes.
    /// Returns the client-side connection (implements `Agent`) for the test
    /// to drive, and keeps the agent-side connection (implements `Client`)
    /// inside a task that forwards session notifications.
    fn wire(spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)>) -> acp::ClientSideConnection {
        wire_with(spawn, TestClient)
    }

    /// Like `wire`, but with a custom client (e.g. one that records
    /// notifications).
    fn wire_with<C: acp::Client + 'static>(
        spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)>,
        client: C,
    ) -> acp::ClientSideConnection {
        let (notif_tx, mut notif_rx) =
            mpsc::unbounded_channel::<(acp::SessionNotification, oneshot::Sender<()>)>();
        // Isolated storage so tests never write to the real agent dir.
        let base_dir = tempfile::tempdir().expect("tempdir").keep();
        let agent = PiAcpAgent::with_base_dir(notif_tx, spawn, base_dir);
        // client -> agent and agent -> client pipes
        let (client_tx, agent_rx) = duplex(64 * 1024);
        let (agent_tx, client_rx) = duplex(64 * 1024);

        let (client_conn, client_io) = acp::ClientSideConnection::new(
            client,
            client_tx.compat_write(),
            client_rx.compat(),
            |fut| {
                tokio::task::spawn_local(fut);
            },
        );
        let (agent_conn, agent_io) = acp::AgentSideConnection::new(
            agent,
            agent_tx.compat_write(),
            agent_rx.compat(),
            |fut| {
                tokio::task::spawn_local(fut);
            },
        );
        tokio::task::spawn_local(client_io);
        tokio::task::spawn_local(agent_io);

        // Forward notifications from the agent to the client connection.
        tokio::task::spawn_local(async move {
            while let Some((notification, ack)) = notif_rx.recv().await {
                let _ = agent_conn.session_notification(notification).await;
                let _ = ack.send(());
            }
        });

        client_conn
    }

    #[tokio::test]
    async fn initialize_new_session_list_load_cancel() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client_conn = wire(spawn);

                // initialize
                let resp = client_conn
                    .initialize(
                        acp::InitializeRequest::new(acp::ProtocolVersion::LATEST)
                            .client_info(acp::Implementation::new("test-client", "0.0.0")),
                    )
                    .await
                    .expect("initialize");
                assert_eq!(resp.protocol_version, acp::ProtocolVersion::LATEST);
                assert!(resp.agent_capabilities.load_session);
                let info = resp.agent_info.expect("agent info");
                assert_eq!(info.name, "pi-coding-agent");

                // new_session
                let resp = client_conn
                    .new_session(acp::NewSessionRequest::new("/tmp"))
                    .await
                    .expect("new_session");
                let sid = resp.session_id;

                // list_sessions
                let resp = client_conn
                    .list_sessions(acp::ListSessionsRequest::new())
                    .await
                    .expect("list_sessions");
                assert_eq!(resp.sessions.len(), 1);
                assert_eq!(resp.sessions[0].session_id, sid);
                assert_eq!(resp.sessions[0].cwd, std::path::PathBuf::from("/tmp"));

                // load_session (in-memory)
                client_conn
                    .load_session(acp::LoadSessionRequest::new(sid.clone(), "/tmp"))
                    .await
                    .expect("load_session");

                // cancel on an idle session is a no-op
                client_conn
                    .cancel(acp::CancelNotification::new(sid))
                    .await
                    .expect("cancel");

                // unknown session -> error
                let err = client_conn
                    .prompt(acp::PromptRequest::new(
                        acp::SessionId::new("nope"),
                        vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))],
                    ))
                    .await
                    .expect_err("prompt on unknown session must fail");
                assert_eq!(err.code, acp::ErrorCode::InvalidParams);
            })
            .await;
    }

    /// The peeked `initialize` frame selects the protocol front-end: a v2
    /// request is served by the v2 server, a v1 request keeps the upstream SDK.
    #[tokio::test]
    async fn routes_by_negotiated_protocol_version() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                for version in [1u16, 2] {
                    let temp = tempfile::tempdir().expect("tempdir");
                    let (client_out, agent_in) = duplex(64 * 1024);
                    let (agent_out, client_in) = duplex(64 * 1024);

                    let mut params = serde_json::json!({
                        "protocolVersion": version,
                        "capabilities": {},
                    });
                    if version >= 2 {
                        params["info"] =
                            serde_json::json!({ "name": "test-client", "version": "0.0.0" });
                    } else {
                        params["clientInfo"] =
                            serde_json::json!({ "name": "test-client", "version": "0.0.0" });
                    }
                    let frame = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 0,
                        "method": "initialize",
                        "params": params,
                    });
                    let mut first = serde_json::to_vec(&frame).expect("serialize frame");
                    first.push(b'\n');

                    let options = AcpOptions {
                        enable_extensions: false,
                        cli_provider: None,
                        cli_model: None,
                        trust_override: Some(false),
                        default_project_trust: None,
                        base_dir: Some(temp.path().to_path_buf()),
                    };
                    tokio::task::spawn_local(async move {
                        let _ = serve(
                            tokio::io::BufReader::new(agent_in),
                            agent_out,
                            first,
                            options,
                        )
                        .await;
                    });

                    let mut reader = tokio::io::BufReader::new(client_in);
                    let mut line = Vec::new();
                    tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        tokio::io::AsyncBufReadExt::read_until(&mut reader, b'\n', &mut line),
                    )
                    .await
                    .expect("timed out waiting for the initialize response")
                    .expect("read initialize response");
                    let response: serde_json::Value =
                        serde_json::from_slice(&line).expect("response is JSON");
                    assert_eq!(
                        response["result"]["protocolVersion"],
                        serde_json::json!(version),
                        "version {version} routed to the wrong front-end: {response}"
                    );
                    if version == 2 {
                        // v2 shape: required `info` + `capabilities`.
                        assert!(response["result"]["info"]["name"].is_string());
                        assert!(response["result"]["capabilities"]["session"].is_object());
                        assert!(response["result"].get("agentCapabilities").is_none());
                    } else {
                        // v1 shape: `agentCapabilities` / `agentInfo`.
                        assert!(response["result"]["agentCapabilities"].is_object());
                        assert!(response["result"].get("capabilities").is_none());
                    }
                    drop(client_out);
                }
            })
            .await;
    }

    #[test]
    fn peeks_the_requested_protocol_version() {
        let v2 =
            br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":2}}"#;
        assert_eq!(peek_protocol_version(v2), 2);
        let v1 =
            br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#;
        assert_eq!(peek_protocol_version(v1), 1);
        // Unknown / malformed frames fall back to v1, which keeps the SDK's
        // fallback-to-latest behaviour.
        assert_eq!(peek_protocol_version(b"not json"), 1);
        let missing = br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#;
        assert_eq!(peek_protocol_version(missing), 1);
    }

    /// `session/new` must advertise slash commands via
    /// `available_commands_update` (file-based + built-in), and
    /// `session/close` must remove the session.
    #[tokio::test]
    async fn new_session_advertises_commands_and_close_removes() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client = RecordingClient::default();
                let notifications = client.notifications.clone();
                let client_conn = wire_with(spawn, client);

                let resp = client_conn
                    .new_session(acp::NewSessionRequest::new("/tmp"))
                    .await
                    .expect("new_session");
                let sid = resp.session_id;

                // The available_commands_update notification is emitted after
                // a short delay; wait for it.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let commands = loop {
                    let found = {
                        let notifs = notifications
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        notifs.iter().find_map(|n| match &n.update {
                            acp::SessionUpdate::AvailableCommandsUpdate(u) => {
                                Some(u.available_commands.clone())
                            }
                            _ => None,
                        })
                    };
                    if let Some(cmds) = found {
                        break cmds;
                    }
                    if std::time::Instant::now() > deadline {
                        panic!("available_commands_update not received");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                };
                let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
                assert!(
                    names.contains(&"compact"),
                    "built-in /compact must be advertised: {names:?}"
                );
                assert!(
                    names.contains(&"session"),
                    "built-in /session must be advertised: {names:?}"
                );

                // session/close removes the session.
                client_conn
                    .close_session(acp::CloseSessionRequest::new(sid.clone()))
                    .await
                    .expect("close_session");
                let err = client_conn
                    .prompt(acp::PromptRequest::new(
                        sid,
                        vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))],
                    ))
                    .await
                    .expect_err("prompt on closed session must fail");
                assert_eq!(err.code, acp::ErrorCode::InvalidParams);
            })
            .await;
    }

    /// `session/new` must return the initial config options (model +
    /// thought_level selectors) so the client can render dropdowns immediately
    /// (matching pi-acp's `newSession` response).
    #[tokio::test]
    async fn new_session_returns_config_options() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client_conn = wire(spawn);

                let resp = client_conn
                    .new_session(acp::NewSessionRequest::new("/tmp"))
                    .await
                    .expect("new_session");
                let options = resp.config_options.expect("config_options");
                let ids: Vec<&str> = options.iter().map(|o| o.id.0.as_ref()).collect();
                assert!(
                    ids.contains(&"model"),
                    "model selector must be advertised: {ids:?}"
                );
                assert!(
                    ids.contains(&"thought_level"),
                    "thought_level selector must be advertised (pi-acp config id): {ids:?}"
                );

                // The model dropdown labels must include the provider prefix
                // (matching pi-acp's `name: \`${provider}/${name}\``) so the
                // client shows which provider each model belongs to.
                let model_option = options
                    .iter()
                    .find(|o| o.id.0.as_ref() == "model")
                    .expect("model option");
                if let acp::SessionConfigKind::Select(sel) = &model_option.kind {
                    let opts = match &sel.options {
                        acp::SessionConfigSelectOptions::Ungrouped(opts) => opts,
                        _ => panic!("model selector must be ungrouped"),
                    };
                    assert!(!opts.is_empty(), "model selector must list models");
                    for opt in opts {
                        assert!(
                            opt.name.contains('/'),
                            "model option label must include provider prefix, got {:?}",
                            opt.name
                        );
                    }
                } else {
                    panic!("model option must be a select");
                }
            })
            .await;
    }

    /// `session/new` with a relative cwd must be rejected (matching pi-acp's
    /// validation).
    #[tokio::test]
    async fn new_session_rejects_relative_cwd() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client_conn = wire(spawn);

                let err = client_conn
                    .new_session(acp::NewSessionRequest::new("relative/path"))
                    .await
                    .expect_err("relative cwd must be rejected");
                assert_eq!(err.code, acp::ErrorCode::InvalidParams);
            })
            .await;
    }

    /// `session/list` must filter by cwd (defaulting to the last session cwd,
    /// matching pi-acp) and include title/updatedAt.
    #[tokio::test]
    async fn list_sessions_filters_by_cwd_and_includes_metadata() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client_conn = wire(spawn);

                let resp = client_conn
                    .new_session(acp::NewSessionRequest::new("/tmp"))
                    .await
                    .expect("new_session");
                let sid = resp.session_id;

                // No cwd → defaults to the last session cwd (/tmp).
                let resp = client_conn
                    .list_sessions(acp::ListSessionsRequest::new())
                    .await
                    .expect("list_sessions");
                assert_eq!(resp.sessions.len(), 1);
                assert_eq!(resp.sessions[0].session_id, sid);
                assert_eq!(resp.sessions[0].cwd, std::path::PathBuf::from("/tmp"));

                // Explicit cwd filter for a different dir → empty.
                let resp = client_conn
                    .list_sessions(acp::ListSessionsRequest::new().cwd("/other"))
                    .await
                    .expect("list_sessions");
                assert_eq!(resp.sessions.len(), 0);
            })
            .await;
    }

    /// `session/set_mode` (thinking level) must succeed and emit a
    /// `current_mode_update` notification.
    #[tokio::test]
    async fn set_session_mode_emits_current_mode_update() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
                    tokio::task::spawn_local(fut);
                });
                let client = RecordingClient::default();
                let notifications = client.notifications.clone();
                let client_conn = wire_with(spawn, client);

                let resp = client_conn
                    .new_session(acp::NewSessionRequest::new("/tmp"))
                    .await
                    .expect("new_session");
                let sid = resp.session_id;

                client_conn
                    .set_session_mode(acp::SetSessionModeRequest::new(
                        sid.clone(),
                        acp::SessionModeId::new("high"),
                    ))
                    .await
                    .expect("set_session_mode");

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let found = {
                        let notifs = notifications
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        notifs.iter().any(|n| {
                            matches!(
                                &n.update,
                                acp::SessionUpdate::CurrentModeUpdate(u)
                                    if u.current_mode_id.0.as_ref() == "high"
                            )
                        })
                    };
                    if found {
                        break;
                    }
                    if std::time::Instant::now() > deadline {
                        panic!("current_mode_update not received");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await;
    }
}
