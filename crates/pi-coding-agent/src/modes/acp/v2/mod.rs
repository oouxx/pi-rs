//! ACP **protocol v2** (preview) front-end for `pi-rs --acp`.
//!
//! ACP v2 is a consolidation release: `session/prompt` only acknowledges
//! insertion (completion arrives as `state_update`), updates are upserts keyed
//! by entity ID, modes are config options, and capabilities use object support
//! markers. See <https://agentclientprotocol.com/protocol/v2/migration>.
//!
//! Because the pinned `agent-client-protocol` crate only implements protocol
//! v1, v2 is served by a small JSON-RPC front-end that
//!
//! * reads newline-delimited JSON-RPC frames from stdin,
//! * answers the v2 method set (`initialize`, `session/new`, `session/list`,
//!   `session/resume`, `session/close`, `session/delete`, `session/prompt`,
//!   `session/cancel`, `session/set_config_option`), and
//! * reuses the existing session layer: [`SessionRegistry`] / `SessionCommand`
//!   keep running the pi `AgentSession`, and [`Projector`] translates the v1
//!   session updates they emit onto v2 `session/update` notifications.
//!
//! The protocol version is negotiated per connection in [`super::run_acp_mode`]:
//! v1 keeps using the upstream SDK; v2 lands here.

mod project;
mod wire;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex as StdMutex};

use agent_client_protocol as acp;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use self::project::Projector;
use self::wire::{RpcError, PROTOCOL_VERSION};

use super::agent::{build_startup_info, extract_prompt, is_thinking_level, resolve_model};
use super::session::{PiSessionItem, SessionCommand, SessionHandle, SessionRegistry};
use crate::core::project_trust::DefaultProjectTrust;

/// CLI options forwarded from the ACP entry point.
pub struct V2Options {
    pub enable_extensions: bool,
    pub cli_provider: Option<String>,
    pub cli_model: Option<String>,
    pub trust_override: Option<bool>,
    pub default_project_trust: Option<DefaultProjectTrust>,
    /// Session storage root; `None` uses the real agent directory. Tests point
    /// this at a temp dir.
    pub base_dir: Option<std::path::PathBuf>,
}

/// Session list page size (matches the v1 implementation and pi-acp).
const PAGE_SIZE: usize = 50;

/// How long `session/close` waits for cancelled foreground work to report its
/// final updates before dropping the session.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the connection waits for dispatched requests after the client
/// closed stdin (ACP: the agent exits once it has finished or stopped work).
const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

struct Server {
    registry: Arc<tokio::sync::Mutex<SessionRegistry>>,
    notif_tx: mpsc::UnboundedSender<(acp::SessionNotification, oneshot::Sender<()>)>,
    out_tx: mpsc::UnboundedSender<Value>,
    spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)>,
    projector: Rc<RefCell<Projector>>,
    initialized: Cell<bool>,
    /// `initialize` may be repeated until the first other request.
    init_window: Cell<bool>,
    closing: StdMutex<HashSet<String>>,
    /// The watcher of the newest prompt per session (used by `session/close`).
    inflight: StdMutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// Number of dispatched requests that have not answered yet, so the
    /// connection can drain briefly after the client closes stdin.
    pending_requests: std::sync::atomic::AtomicUsize,
    drained: tokio::sync::Notify,
    options: V2Options,
}

impl Server {
    fn send(&self, frame: Value) {
        let _ = self.out_tx.send(frame);
    }

    /// Mark a request as finished, waking a draining shutdown.
    fn request_finished(&self) {
        if self
            .pending_requests
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.drained.notify_waiters();
        }
    }

    /// Wait (briefly) for dispatched requests to answer after the client closed
    /// its end of the connection.
    async fn drain_requests(&self) {
        let drained = async {
            while self
                .pending_requests
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                self.drained.notified().await;
            }
        };
        let _ = tokio::time::timeout(DRAIN_GRACE, drained).await;
    }

    /// Emit one `session/update` notification.
    fn emit(&self, session_id: &str, update: Value) {
        self.send(wire::session_update(session_id, update));
    }

    fn is_closing(&self, session_id: &str) -> bool {
        self.closing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(session_id)
    }

    fn track_prompt(&self, session_id: &str, handle: tokio::task::JoinHandle<()>) {
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string(), handle);
    }

    /// Wait for the session's newest prompt watcher to finish (bounded).
    async fn settle_prompt(&self, session_id: &str) {
        let handle = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(CLOSE_GRACE, handle).await;
        }
    }

    async fn handle(&self, session_id: &str) -> Result<SessionHandle, RpcError> {
        let registry = self.registry.lock().await;
        registry
            .get(&acp::SessionId::new(session_id.to_string()))
            .cloned()
            .ok_or_else(|| RpcError::session_not_found(session_id))
    }

    async fn config_options(&self, handle: &SessionHandle) -> Vec<acp::SessionConfigOption> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if handle
            .send(SessionCommand::GetConfigOptions { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    async fn commands(&self, handle: &SessionHandle, cwd: &str) -> Vec<acp::AvailableCommand> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if handle
            .send(SessionCommand::GetCommands { reply: reply_tx })
            .is_ok()
        {
            return reply_rx.await.unwrap_or_default();
        }
        super::agent::fallback_commands(cwd)
    }
}

/// The agent's `info` block (required in v2).
fn implementation() -> Value {
    json!({
        "name": "pi-coding-agent",
        "title": "Pi Coding Agent",
        "version": crate::config::VERSION,
    })
}

/// v2 agent capabilities: object support markers grouped under `session`.
fn agent_capabilities() -> Value {
    let mcp = if cfg!(feature = "mcp") {
        json!({ "stdio": {}, "http": {} })
    } else {
        // Only stdio can be launched without the MCP runtime.
        json!({ "stdio": {} })
    };
    json!({
        "session": {
            "prompt": {
                // Images are passed through to the model; embedded resources
                // are folded into the prompt as text context.
                "image": {},
                "embeddedContext": {},
            },
            "mcp": mcp,
            "delete": {},
        }
    })
}

/// Write serialized frames to the transport in order.
async fn writer_task<W>(mut rx: mpsc::UnboundedReceiver<Value>, mut writer: W)
where
    W: AsyncWriteExt + Unpin,
{
    while let Some(frame) = rx.recv().await {
        let Ok(mut line) = serde_json::to_vec(&frame) else {
            continue;
        };
        line.push(b'\n');
        if writer.write_all(&line).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
}

/// Project the session layer's v1 notifications onto v2 updates and enqueue
/// them. Each notification is acknowledged once its frames are enqueued, which
/// keeps replay ordering (`session/resume`) deterministic.
async fn forward_task(
    mut rx: mpsc::UnboundedReceiver<(acp::SessionNotification, oneshot::Sender<()>)>,
    out_tx: mpsc::UnboundedSender<Value>,
    projector: Rc<RefCell<Projector>>,
) {
    while let Some((notification, ack)) = rx.recv().await {
        let session_id = notification.session_id.0.to_string();
        let updates = projector.borrow_mut().project(&notification);
        for update in updates {
            let _ = out_tx.send(wire::session_update(&session_id, update));
        }
        let _ = ack.send(());
    }
}

/// Serve ACP protocol v2 over `reader` / stdout.
///
/// `first_frame` is the already-consumed `initialize` line that selected v2;
/// it is processed before reading any further frames.
pub async fn run_v2_mode<R, W>(
    reader: R,
    writer: W,
    first_frame: Vec<u8>,
    options: V2Options,
) -> i32
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWriteExt + Unpin + 'static,
{
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::task::spawn_local(writer_task(out_rx, writer));

    let (notif_tx, notif_rx) = mpsc::unbounded_channel();
    let projector = Rc::new(RefCell::new(Projector::new()));
    tokio::task::spawn_local(forward_task(notif_rx, out_tx.clone(), projector.clone()));

    let spawn: Arc<dyn Fn(LocalBoxFuture<'static, ()>)> = Arc::new(|fut| {
        tokio::task::spawn_local(fut);
    });

    let server = Rc::new(Server {
        registry: Arc::new(tokio::sync::Mutex::new(SessionRegistry::with_base_dir(
            options
                .base_dir
                .clone()
                .unwrap_or_else(crate::config::get_sessions_dir),
        ))),
        notif_tx,
        out_tx,
        spawn,
        projector,
        initialized: Cell::new(false),
        init_window: Cell::new(true),
        closing: StdMutex::new(HashSet::new()),
        inflight: StdMutex::new(HashMap::new()),
        pending_requests: std::sync::atomic::AtomicUsize::new(0),
        drained: tokio::sync::Notify::new(),
        options,
    });

    let mut reader = tokio::io::BufReader::new(reader);
    let mut pending = Some(first_frame);
    loop {
        let line = match pending.take() {
            Some(line) => line,
            None => {
                let mut buf = Vec::new();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => buf,
                }
            }
        };
        handle_frame(&server, &line);
    }

    // The client closed the connection. Give already-dispatched requests a
    // brief chance to answer, then stop any processes the agent started
    // (matching the v1 shutdown path).
    server.drain_requests().await;
    crate::utils::shell::kill_tracked_detached_children();
    0
}

/// Parse and dispatch one JSON-RPC frame.
fn handle_frame(server: &Rc<Server>, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let frame: Value = match serde_json::from_str(text) {
        Ok(frame) => frame,
        Err(_) => {
            server.send(wire::error_response(
                &Value::Null,
                &RpcError::new(-32700, "Parse error"),
            ));
            return;
        }
    };
    if frame.is_array() {
        // ACP does not use JSON-RPC batches in v2.
        server.send(wire::error_response(
            &Value::Null,
            &RpcError::new(-32600, "Invalid Request: batches are not supported"),
        ));
        return;
    }
    let Some(object) = frame.as_object() else {
        server.send(wire::error_response(
            &Value::Null,
            &RpcError::new(-32600, "Invalid Request"),
        ));
        return;
    };
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        // A response to a request we sent: nothing outstanding in v2.
        return;
    };
    let method = method.to_string();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));

    match object.get("id") {
        Some(id) if !id.is_null() => {
            let id = id.clone();
            // `initialize` is answered inline so the handshake completes before
            // the next frame is dispatched (clients may pipeline frames).
            if method == "initialize" {
                let response = if server.init_window.get() {
                    match initialize(server, &params) {
                        Ok(result) => wire::response(&id, result),
                        Err(error) => wire::error_response(&id, &error),
                    }
                } else {
                    wire::error_response(
                        &id,
                        &RpcError::new(-32600, "Invalid Request: already initialized"),
                    )
                };
                server.send(response);
                return;
            }
            if !server.initialized.get() {
                server.send(wire::error_response(
                    &id,
                    &RpcError::new(-32600, "Invalid Request: not initialized"),
                ));
                return;
            }
            // The first non-initialize request closes the re-initialize window.
            server.init_window.set(false);
            server
                .pending_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let server = server.clone();
            tokio::task::spawn_local(async move {
                let response = match route(&server, &method, &params).await {
                    Ok(result) => wire::response(&id, result),
                    Err(error) => wire::error_response(&id, &error),
                };
                server.send(response);
                server.request_finished();
            });
        }
        Some(_) => {
            // v2 request ids must not be null.
            server.send(wire::error_response(
                &Value::Null,
                &RpcError::new(-32600, "Invalid Request: null request id"),
            ));
        }
        None => {
            let server = server.clone();
            tokio::task::spawn_local(async move {
                handle_notification(&server, &method, params).await;
            });
        }
    }
}

async fn handle_notification(server: &Rc<Server>, method: &str, params: Value) {
    // Only `session/cancel` is a client notification in v2; unknown
    // notifications are ignored.
    if method == "session/cancel" {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        // Cancelling an unknown or idle session is a silent no-op.
        if let Ok(handle) = server.handle(session_id).await {
            let _ = handle.send(SessionCommand::Cancel);
        }
    }
}

async fn route(server: &Rc<Server>, method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "initialize" => initialize(server, params),
        "session/new" => new_session(server, params).await,
        "session/list" => list_sessions(server, params).await,
        "session/resume" => resume_session(server, params).await,
        "session/close" => close_session(server, params).await,
        "session/delete" => delete_session(server, params).await,
        "session/prompt" => prompt(server, params).await,
        "session/set_config_option" => set_config_option(server, params).await,
        // `session/set_mode` and `session/load` were removed in v2; unknown
        // optional methods are answered with "method not found".
        _ => Err(RpcError::method_not_found(method)),
    }
}

fn initialize(server: &Server, params: &Value) -> Result<Value, RpcError> {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("protocolVersion must be an integer"))?;
    let requested = u16::try_from(requested)
        .map_err(|_| RpcError::invalid_params("protocolVersion is out of range"))?;
    if requested < PROTOCOL_VERSION {
        return Err(RpcError::unsupported_protocol_version(requested));
    }
    server.initialized.set(true);
    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "info": implementation(),
        "capabilities": agent_capabilities(),
        "authMethods": [],
    }))
}

async fn new_session(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let cwd = wire::absolute_path(params.get("cwd").unwrap_or(&Value::Null), "cwd")?;
    let mcp = wire::mcp_servers(params)?;

    let session_id = {
        let mut registry = server.registry.lock().await;
        registry.set_trust_policy(
            server.options.trust_override,
            server.options.default_project_trust,
        );
        registry
            .create(
                &cwd,
                &mcp,
                server.notif_tx.clone(),
                &server.spawn,
                server.options.enable_extensions,
                server.options.cli_provider.clone(),
                server.options.cli_model.clone(),
            )
            .await
            .map_err(|error| RpcError::new(-32603, error))?
    };
    let session_id = session_id.0.to_string();
    server.projector.borrow_mut().open(&session_id);

    // Startup info block (emitted as the first chunk of the first prompt).
    if let Ok(handle) = server.handle(&session_id).await {
        let _ = handle.send(SessionCommand::SetStartupInfo {
            text: build_startup_info(&cwd),
        });
        let options = server.config_options(&handle).await;
        let commands = server.commands(&handle, &cwd).await;
        return Ok(json!({
            "sessionId": session_id,
            "configOptions": wire::config_options_value(&options),
            "availableCommands": wire::commands_value(&commands),
        }));
    }
    Ok(json!({ "sessionId": session_id }))
}

async fn list_sessions(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let filter = match params.get("cwd") {
        None | Some(Value::Null) => None,
        Some(_) => Some(wire::absolute_path(
            params.get("cwd").unwrap_or(&Value::Null),
            "cwd",
        )?),
    };
    let offset = match params.get("cursor") {
        None | Some(Value::Null) => 0,
        Some(Value::String(cursor)) => cursor
            .parse::<usize>()
            .map_err(|_| RpcError::invalid_params("invalid cursor"))?,
        Some(_) => return Err(RpcError::invalid_params("cursor must be a string")),
    };

    let mut sessions: Vec<PiSessionItem> = {
        let registry = server.registry.lock().await;
        let mut by_id: HashMap<String, PiSessionItem> =
            super::session::scan_pi_sessions(registry.base_dir())
                .into_iter()
                .map(|item| (item.session_id.clone(), item))
                .collect();
        for info in registry.list() {
            let id = info.session_id.0.to_string();
            let cwd = info.cwd.to_string_lossy().to_string();
            by_id.entry(id.clone()).or_insert(PiSessionItem {
                session_id: id,
                cwd,
                title: info.title.clone(),
                updated_at: info.updated_at.clone(),
            });
        }
        by_id.into_values().collect()
    };
    // Most recent first.
    sessions.sort_by(|a, b| {
        let a = a.updated_at.as_deref().unwrap_or_default();
        let b = b.updated_at.as_deref().unwrap_or_default();
        b.cmp(a)
    });
    if let Some(cwd) = &filter {
        sessions.retain(|item| item.cwd == *cwd);
    }

    let page: Vec<Value> = sessions
        .iter()
        .skip(offset)
        .take(PAGE_SIZE)
        .map(|item| {
            wire::session_info(
                &item.session_id,
                &item.cwd,
                item.title.as_deref(),
                item.updated_at.as_deref(),
            )
        })
        .collect();
    let mut result = json!({ "sessions": page });
    if offset + PAGE_SIZE < sessions.len() {
        result["nextCursor"] = json!((offset + PAGE_SIZE).to_string());
    }
    Ok(result)
}

async fn resume_session(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?
        .to_string();
    let cwd = wire::absolute_path(params.get("cwd").unwrap_or(&Value::Null), "cwd")?;
    let mcp = wire::mcp_servers(params)?;
    let replay = match params.get("replayFrom") {
        None | Some(Value::Null) => false,
        Some(Value::Object(cursor)) => match cursor.get("type").and_then(Value::as_str) {
            Some("start") => true,
            Some(other) => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported replay cursor: {other}"
                )));
            }
            None => return Err(RpcError::invalid_params("replayFrom requires a `type`")),
        },
        Some(_) => return Err(RpcError::invalid_params("replayFrom must be an object")),
    };

    server.projector.borrow_mut().open(&session_id);

    // Enter replay mode *before* the session task starts emitting history so
    // every replayed entity is primed correctly.
    if replay {
        server
            .projector
            .borrow_mut()
            .set_replaying(&session_id, true);
    }
    let load_result = {
        let mut registry = server.registry.lock().await;
        registry.set_trust_policy(
            server.options.trust_override,
            server.options.default_project_trust,
        );
        registry
            .load(
                &acp::SessionId::new(session_id.clone()),
                &mcp,
                server.notif_tx.clone(),
                &server.spawn,
                Some(&cwd),
                replay,
            )
            .await
    };
    if load_result.is_err() {
        server
            .projector
            .borrow_mut()
            .set_replaying(&session_id, false);
        return Err(RpcError::session_not_found(&session_id));
    }

    // Barrier: the session task awaits each replay notification's ack before it
    // processes commands, so this reply proves the replay was written out.
    let handle = server.handle(&session_id).await?;
    let options = server.config_options(&handle).await;
    if request_replay_completion(server, &session_id, replay) {
        server.emit(&session_id, json!({ "sessionUpdate": "replay_complete" }));
    }
    // Current-state snapshot (required for every successful resume).
    server.emit(&session_id, wire::state_update("idle", None, None));
    let commands = server.commands(&handle, &cwd).await;
    Ok(json!({
        "configOptions": wire::config_options_value(&options),
        "availableCommands": wire::commands_value(&commands),
    }))
}

/// Leave replay mode (when it was entered) and report whether the
/// `replay_complete` marker must be sent.
fn request_replay_completion(server: &Server, session_id: &str, replay: bool) -> bool {
    if !replay {
        return false;
    }
    server
        .projector
        .borrow_mut()
        .set_replaying(session_id, false);
    true
}

async fn close_session(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?
        .to_string();
    // Closing cancels foreground work; the final updates and the idle
    // `cancelled` state must reach the client before the response.
    stop_session(server, &session_id).await;
    {
        let mut registry = server.registry.lock().await;
        // Closing detaches the session; the persisted history stays resumable.
        registry.close(&acp::SessionId::new(session_id.clone()));
    }
    server.projector.borrow_mut().close(&session_id);
    release_session(server, &session_id);
    Ok(json!({}))
}

async fn delete_session(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?
        .to_string();
    // Deleting also cancels ongoing work (idempotent for unknown sessions).
    stop_session(server, &session_id).await;
    {
        let mut registry = server.registry.lock().await;
        registry.delete(&acp::SessionId::new(session_id.clone()));
    }
    server.projector.borrow_mut().close(&session_id);
    release_session(server, &session_id);
    Ok(json!({}))
}

/// Cancel a session's foreground work and wait for it to report its final
/// updates. The `closing` flag makes the pending prompt watcher report
/// `cancelled` instead of an error.
async fn stop_session(server: &Rc<Server>, session_id: &str) {
    server
        .closing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id.to_string());
    if let Ok(handle) = server.handle(session_id).await {
        let _ = handle.send(SessionCommand::Cancel);
    }
    server.settle_prompt(session_id).await;
}

fn release_session(server: &Server, session_id: &str) {
    server
        .closing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session_id);
}

async fn prompt(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?
        .to_string();
    let handle = server.handle(&session_id).await?;
    let (_, blocks) = wire::prompt_blocks(params)?;
    let (text, images) = extract_prompt(&blocks);
    let content = params.get("prompt").cloned().unwrap_or_else(|| json!([]));

    let message_id = server.projector.borrow_mut().begin_turn(&session_id);
    let (reply_tx, reply_rx) = oneshot::channel();
    handle
        .send(SessionCommand::Prompt {
            text,
            images,
            reply: reply_tx,
        })
        .map_err(|_| RpcError::session_not_found(&session_id))?;

    // Acceptance == insertion: report the user message and start foreground
    // work, then acknowledge with the message ID (completion follows as an
    // idle `state_update`).
    server.emit(&session_id, wire::user_message(&message_id, content));
    server.emit(&session_id, wire::state_update("running", None, None));

    let watcher_server = server.clone();
    let watcher_session = session_id.clone();
    let watcher = tokio::task::spawn_local(async move {
        let outcome = match reply_rx.await {
            Ok(Ok(response)) => PromptOutcome::Completed(response.stop_reason),
            Ok(Err(message)) => PromptOutcome::Failed(message),
            // The reply channel closed: the session task went away.
            Err(_) => PromptOutcome::Dropped,
        };
        let closing = watcher_server.is_closing(&watcher_session);
        let (stop_reason, error) = prompt_completion(&outcome, closing);
        watcher_server.emit(
            &watcher_session,
            wire::state_update("idle", Some(&stop_reason), error),
        );
    });
    server.track_prompt(&session_id, watcher);
    Ok(json!({ "messageId": message_id }))
}

/// How a prompt turn ended, as seen by the completion watcher.
enum PromptOutcome {
    /// The session task reported a stop reason.
    Completed(acp::StopReason),
    /// The turn failed after the user message was inserted.
    Failed(String),
    /// The session task disappeared (closed / shut down).
    Dropped,
}

/// Map a prompt turn's outcome onto the v2 idle `state_update`.
///
/// v2 moved completion out of the `session/prompt` response: once the user
/// message is inserted, failures end foreground work with `stopReason: "error"`
/// and the JSON-RPC error object instead of failing the request.
fn prompt_completion(outcome: &PromptOutcome, closing: bool) -> (String, Option<Value>) {
    match outcome {
        PromptOutcome::Completed(reason) => (wire::stop_reason_name(reason).to_string(), None),
        PromptOutcome::Failed(message) => (
            "error".to_string(),
            Some(wire::error_object(&RpcError::new(-32603, message.clone()))),
        ),
        // A close/cancel drops the reply channel: that is a cancellation.
        PromptOutcome::Dropped if closing => ("cancelled".to_string(), None),
        PromptOutcome::Dropped => (
            "error".to_string(),
            Some(wire::error_object(&RpcError::new(-32603, "session closed"))),
        ),
    }
}

async fn set_config_option(server: &Rc<Server>, params: &Value) -> Result<Value, RpcError> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?
        .to_string();
    let config_id = params
        .get("configId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("configId is required"))?
        .to_string();
    let value = match params.get("type").and_then(Value::as_str) {
        Some("id") => params
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("`value` must be a string"))
            .map(str::to_string)?,
        Some("boolean") => {
            return Err(RpcError::invalid_params(
                "boolean config options are not supported",
            ));
        }
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "unsupported config value type: {other}"
            )));
        }
        None => return Err(RpcError::invalid_params("`type` is required")),
    };
    let handle = server.handle(&session_id).await?;

    match config_id.as_str() {
        // `thought_level` is the pi-acp config id; `thinking_level` is the
        // legacy spelling kept for older clients.
        "thought_level" | "thinking_level" => {
            if !is_thinking_level(&value) {
                return Err(RpcError::invalid_params(format!(
                    "Unknown thinking level: {value}"
                )));
            }
            let (reply_tx, reply_rx) = oneshot::channel();
            handle
                .send(SessionCommand::SetThinkingLevel {
                    level: value,
                    reply: reply_tx,
                })
                .map_err(|_| RpcError::session_not_found(&session_id))?;
            reply_rx
                .await
                .map_err(|_| RpcError::session_not_found(&session_id))?
                .map_err(|error| RpcError::new(-32603, error))?;
        }
        "model" => {
            let model = resolve_model(&value)
                .await
                .map_err(|error| RpcError::new(i64::from(i32::from(error.code)), error.message))?;
            let (reply_tx, reply_rx) = oneshot::channel();
            handle
                .send(SessionCommand::SetModel {
                    model,
                    reply: reply_tx,
                })
                .map_err(|_| RpcError::session_not_found(&session_id))?;
            reply_rx
                .await
                .map_err(|_| RpcError::session_not_found(&session_id))?
                .map_err(|error| RpcError::new(-32603, error))?;
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown config option: {other}"
            )));
        }
    }

    let options = server.config_options(&handle).await;
    let value = wire::config_options_value(&options);
    server.emit(
        &session_id,
        json!({ "sessionUpdate": "config_option_update", "configOptions": value }),
    );
    Ok(json!({ "configOptions": value }))
}

#[cfg(test)]
mod tests;
