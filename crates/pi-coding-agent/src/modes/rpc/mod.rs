pub mod handler;
pub mod jsonl;
pub mod rpc_types;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::core::agent_session::{AgentSession, AgentSessionEvent};
use crate::core::extensions::ExtensionUIContext;
use crate::core::model_registry::ModelRegistry;
use crate::core::sdk::{create_agent_session, CreateAgentSessionOptions};

use super::rpc::handler::handle_command;
use super::rpc::jsonl::serialize_json_line;
use super::rpc::rpc_types::*;

/// Mirror of TS `modes/json-event.ts` `toJsonEvent()`.
///
/// The RPC wire format matches the TS `AgentSessionEvent` shape:
/// a `type`-discriminated union with camelCase fields. `message_update`
/// events are delta-only (TS 0.84): the cumulative `message` snapshot and
/// the `partial` snapshot inside `assistantMessageEvent` are stripped
/// (`message_start` provides the initial message, deltas build it, and
/// `message_end` provides the final authoritative message); cumulative
/// `usage` is kept because its size is constant.
fn to_json_event(event: &AgentSessionEvent) -> serde_json::Value {
    crate::modes::json_event::to_json_event(event)
}

/// Removes a pending extension-dialog entry when the awaiting future is
/// dropped (abort/cancel) instead of leaving the oneshot sender in the map
/// forever. Removal is idempotent with the normal response/timeout paths.
struct PendingDialogGuard {
    id: String,
    pending: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>,
        >,
    >,
}

impl Drop for PendingDialogGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Build the RPC-mode extension UI context, matching TS
/// `createExtensionUIContext()`: dialog methods (`select`, `input`) emit an
/// `extension_ui_request` on stdout and block until the client replies with
/// `extension_ui_response`; fire-and-forget methods (`notify`, `set_status`,
/// `set_widget`, `set_title`, `set_editor_text`) emit the request without
/// waiting.
fn create_rpc_ui_context(
    output_tx: std::sync::mpsc::SyncSender<String>,
    pending: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>,
        >,
    >,
) -> ExtensionUIContext {
    use std::sync::PoisonError;

    // Fire-and-forget request: emit `extension_ui_request` and return.
    let fire_and_forget = {
        let output_tx = output_tx.clone();
        move |request: serde_json::Value| {
            let line = serialize_json_line(&request);
            let _ = output_tx.send(line);
        }
    };

    // Dialog request: emit `extension_ui_request`, register a oneshot, and
    // await the client's `extension_ui_response` (matching TS
    // `createDialogPromise`). `opts.timeout` (ms) short-circuits with the
    // caller's default value, mirroring TS `setTimeout(() => resolve(default))`.
    let dialog = {
        let output_tx = output_tx.clone();
        let pending = pending.clone();
        move |mut request: serde_json::Value| {
            let output_tx = output_tx.clone();
            let pending = pending.clone();
            Box::pin(async move {
                let timeout_ms = request
                    .get("timeout")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|ms| *ms > 0);
                let id = uuid::Uuid::new_v4().to_string();
                request["id"] = serde_json::Value::String(id.clone());
                let (tx, rx) = tokio::sync::oneshot::channel();
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id.clone(), tx);
                let _pending_guard = PendingDialogGuard {
                    id: id.clone(),
                    pending: pending.clone(),
                };
                let line = serialize_json_line(&request);
                let _ = output_tx.send(line);
                let resolved = match timeout_ms {
                    Some(ms) => {
                        let dur = std::time::Duration::from_millis(ms);
                        match tokio::time::timeout(dur, rx).await {
                            Ok(Ok(resp)) => resp,
                            // Timed out (or sender dropped): drop the pending
                            // entry so a late response is ignored.
                            Ok(Err(_)) | Err(_) => {
                                pending
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .remove(&id);
                                serde_json::Value::Null
                            }
                        }
                    }
                    None => match rx.await {
                        Ok(resp) => resp,
                        Err(_) => serde_json::Value::Null,
                    },
                };
                resolved
            })
        }
    };

    // `ui.confirm(title, message)` → `{method: "confirm"}`; `confirmed`
    // defaults to false (TS `createDialogPromise(opts, false, …)`).
    let confirm = {
        let dialog = dialog.clone();
        Arc::new(move |title: &str, message: &serde_json::Value| {
            let dialog = dialog.clone();
            let title = title.to_string();
            // 对齐 TS `ctx.ui.confirm(title, message: string)`：字符串值直接
            // 展开成纯文本，其他值转成字符串。
            let message = match message {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let request = serde_json::json!({
                "type": "extension_ui_request",
                "method": "confirm",
                "title": title,
                "message": message,
            });
            // `confirm` is a plain sync `Fn` in the Rust extension API: block
            // the calling worker on the dialog future (the TUI bridge blocks its
            // thread the same way). `block_in_place` is only legal on a
            // multi-threaded runtime; on a current-thread runtime we cannot
            // block without deadlocking the only worker, so deny (TS default).
            let handle = tokio::runtime::Handle::try_current();
            let Ok(handle) = handle else {
                return false;
            };
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return false;
            }
            let fut = dialog(request);
            tokio::task::block_in_place(|| {
                handle.block_on(async move {
                    let resp = fut.await;
                    if resp.get("cancelled").and_then(serde_json::Value::as_bool) == Some(true) {
                        false
                    } else {
                        resp.get("confirmed")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false)
                    }
                })
            })
        })
    };

    let select = {
        let dialog = dialog.clone();
        Arc::new(
            move |title: &str, options: &[String], opts: Option<&serde_json::Value>| {
                let dialog = dialog.clone();
                let title = title.to_string();
                let options: Vec<String> = options.to_vec();
                let opts = opts.cloned();
                Box::pin(async move {
                    let mut req = serde_json::json!({
                        "type": "extension_ui_request",
                        "method": "select",
                        "title": title,
                        "options": options,
                    });
                    if let Some(opts) = opts {
                        if let Some(timeout) = opts.get("timeout") {
                            req["timeout"] = timeout.clone();
                        }
                    }
                    let resp = dialog(req).await;
                    if resp.get("cancelled").and_then(|v| v.as_bool()) == Some(true) {
                        None
                    } else {
                        resp.get("value")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    }
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
            },
        )
    };

    let input = {
        let dialog = dialog.clone();
        Arc::new(
            move |title: &str, placeholder: Option<&str>, opts: Option<&serde_json::Value>| {
                let dialog = dialog.clone();
                let title = title.to_string();
                let placeholder = placeholder.map(|s| s.to_string());
                let opts = opts.cloned();
                Box::pin(async move {
                    let mut req = serde_json::json!({
                        "type": "extension_ui_request",
                        "method": "input",
                        "title": title,
                    });
                    if let Some(p) = placeholder {
                        req["placeholder"] = serde_json::Value::String(p);
                    }
                    if let Some(opts) = opts {
                        if let Some(timeout) = opts.get("timeout") {
                            req["timeout"] = timeout.clone();
                        }
                    }
                    let resp = dialog(req).await;
                    if resp.get("cancelled").and_then(|v| v.as_bool()) == Some(true) {
                        None
                    } else {
                        resp.get("value")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    }
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
            },
        )
    };

    // `ui.editor(title, prefill?)` → `{method: "editor"}` (TS `editor()`
    // dialog: resolves `undefined` when cancelled).
    let editor = {
        let dialog = dialog.clone();
        Arc::new(move |title: &str, prefill: Option<&str>| {
            let dialog = dialog.clone();
            let title = title.to_string();
            let prefill = prefill.map(str::to_string);
            Box::pin(async move {
                let mut req = serde_json::json!({
                    "type": "extension_ui_request",
                    "method": "editor",
                    "title": title,
                });
                if let Some(p) = prefill {
                    req["prefill"] = serde_json::Value::String(p);
                }
                let resp = dialog(req).await;
                if resp.get("cancelled").and_then(|v| v.as_bool()) == Some(true) {
                    None
                } else {
                    resp.get("value")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                }
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        })
    };

    let notify = {
        let fire_and_forget = fire_and_forget.clone();
        Arc::new(move |msg: &str, level: &serde_json::Value| {
            // 原版协议 notifyType 为字符串；调用方传 `{"level": "info"}`。
            let notify_type = level
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("info");
            let req = serde_json::json!({
                "type": "extension_ui_request",
                "method": "notify",
                "message": msg,
                "notifyType": notify_type,
            });
            fire_and_forget(req);
        })
    };

    let set_status = {
        let fire_and_forget = fire_and_forget.clone();
        Arc::new(move |key: &str, text: &str| {
            let req = serde_json::json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": key,
                "statusText": text,
            });
            fire_and_forget(req);
        })
    };

    let set_widget = {
        let fire_and_forget = fire_and_forget.clone();
        Arc::new(
            move |key: &str, lines: Option<&[String]>, _opts: Option<&serde_json::Value>| {
                let req = serde_json::json!({
                    "type": "extension_ui_request",
                    "method": "setWidget",
                    "widgetKey": key,
                    "widgetLines": lines,
                });
                fire_and_forget(req);
            },
        )
    };

    let set_title = {
        let fire_and_forget = fire_and_forget.clone();
        Arc::new(move |title: &str| {
            let req = serde_json::json!({
                "type": "extension_ui_request",
                "method": "setTitle",
                "title": title,
            });
            fire_and_forget(req);
        })
    };

    let set_editor_text = {
        let fire_and_forget = fire_and_forget.clone();
        Arc::new(move |text: &str| {
            let req = serde_json::json!({
                "type": "extension_ui_request",
                "method": "set_editor_text",
                "text": text,
            });
            fire_and_forget(req);
        })
    };

    ExtensionUIContext {
        get_editor_text: std::sync::Arc::new(String::new),
        set_working_visible: std::sync::Arc::new(|_| {}),
        set_working_message: std::sync::Arc::new(|_| {}),
        notify,
        set_status,
        confirm,
        select,
        input,
        editor,
        set_widget,
        set_title,
        set_editor_text,
    }
}

/// Run the RPC mode: read JSON commands from stdin, output JSON events/responses
/// to stdout, and drive the agent session.
///
/// Protocol:
/// - Commands: JSON objects with `type` field on stdin (one per line)
/// - Responses: JSON objects on stdout with `type: "response"`
/// - Events: JSON objects on stdout with `type: "event"` streamed as they occur
pub async fn run_rpc_mode(
    extension_paths: Vec<String>,
    extension_flags: std::collections::HashMap<String, String>,
    enable_extensions: bool,
    cli_provider: Option<String>,
    cli_model: Option<String>,
    trust_override: Option<bool>,
    default_project_trust: Option<crate::core::project_trust::DefaultProjectTrust>,
) -> i32 {
    // Generic agent attribution markers (TS rpc-entry.ts, 0.84.0).
    if std::env::var("PI_CODING_AGENT").is_err() {
        std::env::set_var("PI_CODING_AGENT", "true");
    }
    if std::env::var("AI_AGENT").is_err() {
        std::env::set_var("AI_AGENT", "pi");
    }
    // ── Single output channel for all stdout writes ────────────────────
    // Both event streaming and synchronous responses go through this channel,
    // ensuring no interleaving on stdout. Created before the session so the
    // extension UI context can emit `extension_ui_request` lines.
    //
    // Bounded on purpose: a client that stops reading used to let queued
    // event lines grow without bound. Senders block once the buffer is full
    // (the same backpressure TS applies via `waitForRawStdoutBackpressure`).
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel::<String>(1024);

    // A dedicated writer thread owns stdout. A blocking `send` from the
    // command loop/event listeners is what makes the bound effective.
    std::thread::spawn(move || {
        use std::io::Write;
        let stdout = std::io::stdout();
        while let Ok(line) = output_rx.recv() {
            let mut handle = stdout.lock();
            let _ = handle.write_all(line.as_bytes());
            let _ = handle.flush();
        }
    });

    // Pending extension UI dialogs awaiting the client's `extension_ui_response`
    // (shared by the UI context and the main loop's response handling).
    let pending_extension_requests: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>,
        >,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // ── Build a minimal agent session ──────────────────────────────────
    let agent_dir = crate::config::get_agent_dir();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());

    let ui_context = create_rpc_ui_context(output_tx.clone(), pending_extension_requests.clone());

    let sdk_options = CreateAgentSessionOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.to_string_lossy().to_string()),
        model: None,
        thinking_level: None,
        scoped_models: None,
        no_tools: None,
        tools: None,
        exclude_tools: None,
        custom_prompt: None,
        append_system_prompt: None,
        session_name: None,
        stream_fn: None,
        convert_to_llm: None,
        extension_paths,
        extension_flags: Some(extension_flags),
        enable_extensions,
        persist_session: false,
        session_file: None,
        fork_from: None,
        session_dir: None,
        // Built-in Rust extensions are built inside `create_agent_session`,
        // filtered by settings `extensionsEnabled`.
        extension_registry: None,
        cli_provider,
        cli_model,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: Some(ui_context),
        trust_override,
        default_project_trust,
        custom_tools: None,
        tools_options: None,
    };

    let (session, _result) = match create_agent_session(sdk_options).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("RPC init error: {e}");
            return 1;
        }
    };
    // TS `ctx.mode = "rpc"` (rpc-mode.ts) — extensions branch on it.
    let mut session = session;
    session.set_extension_mode(pi_extension_api::extension_mode::RPC);

    // Shared so the prompt command can run in its own task while the command
    // loop keeps reading stdin (TS does not await `session.prompt`).
    let session = Arc::new(session);

    let rpc_builtins = ModelRegistry::builtin_models_list();
    let model_registry = ModelRegistry::new(rpc_builtins);

    // Bind extension error reporting (matching TS rebindSession's
    // bindExtensions({ onError }) which outputs `extension_error` events).
    {
        let output_tx_for_errors = output_tx.clone();
        session
            .bind_extensions(crate::core::agent_session::ExtensionBindings {
                on_error: Some(Box::new(
                    move |err: &crate::core::agent_session::ExtensionError| {
                        let line = serialize_json_line(&serde_json::json!({
                            "type": "extension_error",
                            "extensionPath": err.extension_path,
                            "event": err.event,
                            "error": err.error,
                        }));
                        let _ = output_tx_for_errors.send(line);
                    },
                )),
                ..Default::default()
            })
            .await;
    }

    // ── Signal handling ────────────────────────────────────────────────
    // Track which signal was received for correct exit code (matching TS:
    // SIGHUP → 129, SIGTERM → 143). Use an atomic to communicate to main loop.
    // Unix signals only; Windows falls back to Ctrl+C (SIGTERM-equivalent).
    let signal_received = Arc::new(AtomicU8::new(0));
    let sig_recv = signal_received.clone();

    #[cfg(unix)]
    {
        let mut term_signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut hang_signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

        tokio::spawn(async move {
            tokio::select! {
                _ = async {
                    if let Some(ref mut sig) = term_signal { sig.recv().await; }
                    sig_recv.store(1, Ordering::SeqCst); // SIGTERM
                } => {}
                _ = async {
                    if let Some(ref mut sig) = hang_signal { sig.recv().await; }
                    sig_recv.store(2, Ordering::SeqCst); // SIGHUP
                } => {}
            }
        });
    }
    #[cfg(not(unix))]
    {
        let sig_recv = sig_recv.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            sig_recv.store(1, Ordering::SeqCst); // treat Ctrl+C as SIGTERM
        });
    }

    // ── Event streaming setup ──────────────────────────────────────────
    let mut handler_state =
        handler::RpcHandlerState::new(output_tx.clone(), pending_extension_requests.clone());

    // Shutdown coordination: `shutdown` sets `handler_state.shutdown_requested`;
    // if a prompt is running, the main loop waits for `agent_settled` (TS
    // `checkShutdownRequested`). The watch channel signals it from the subscription.
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    // ── Global session event subscription ──────────────────────────────
    // Subscribe to ALL session events and forward to stdout (TS
    // `session.subscribe`); the subscription is re-created after
    // new_session/switch_session (TS `rebindSession`).
    let subscribe_events = |session: &AgentSession| {
        let output_tx_for_session = output_tx.clone();
        let shutdown_flag_for_events = shutdown_requested.clone();
        let shutdown_tx_for_events = shutdown_tx.clone();
        session.subscribe_session_events(std::sync::Arc::new(move |event: AgentSessionEvent| {
            // Serialize event to JSON and forward to output channel.
            // Use to_json_event() to match the TS RPC wire shape exactly
            // (type-discriminated union, camelCase fields, no `partial` snapshot).
            let json = to_json_event(&event);
            let line = serialize_json_line(&json);
            let _ = output_tx_for_session.send(line);
            // Check for agent_settled to trigger shutdown check (matching TS
            // `checkShutdownRequested` which runs on agent_settled).
            if matches!(event, AgentSessionEvent::AgentSettled)
                && shutdown_flag_for_events.load(Ordering::SeqCst)
            {
                let _ = shutdown_tx_for_events.send(true);
            }
        }))
    };
    let mut session_event_handle = subscribe_events(session.as_ref());

    // ── Stdin reader task ────────────────────────────────────────────
    // Read commands on their own task so `extension_ui_response` can resolve a
    // pending extension dialog while the main loop is inside another command
    // (the prompt is spawned, but `compact` and friends still await). The
    // queue is bounded; extension responses bypass it entirely.
    let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
    {
        let pending = pending_extension_requests.clone();
        tokio::spawn(async move {
            let stdin = tokio::io::stdin();
            let mut lines = BufReader::new(stdin).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                    if value.get("type").and_then(|t| t.as_str()) == Some("extension_ui_response") {
                        if let Some(id) = value.get("id").and_then(|i| i.as_str()) {
                            let sender = pending
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(id);
                            if let Some(sender) = sender {
                                let _ = sender.send(value);
                            }
                        }
                        continue;
                    }
                }
                if line_tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    let mut shutdown = false;

    // Shutdown re-entrancy guard (matching TS `shuttingDown` flag)
    while !shutdown {
        // Check signal flag (matching TS signal handlers with correct exit codes)
        let sig = signal_received.load(Ordering::SeqCst);
        if sig != 0 {
            // Kill tracked detached children (matching TS killTrackedDetachedChildren())
            crate::utils::shell::kill_tracked_detached_children();
            session.dispose_inner().await;
            // Match TS exit codes: SIGHUP → 129, SIGTERM → 143
            return if sig == 2 { 129 } else { 143 };
        }

        // Wait for the next command, or for a shutdown request to complete
        // (signaled by the agent_settled event handler when a prompt was
        // running — matching TS `checkShutdownRequested` on agent_settled).
        let line = tokio::select! {
            line = line_rx.recv() => line,
            _ = shutdown_rx.changed() => {
                shutdown = true;
                continue;
            }
        };

        let line = match line {
            Some(l) => l,
            None => break, // stdin EOF
        };

        if line.trim().is_empty() {
            continue;
        }

        // Parse as generic Value first to extract id and type for error reporting.
        let parsed_value: Option<serde_json::Value> = serde_json::from_str(&line).ok();
        let cmd_type = parsed_value.as_ref().and_then(|v| {
            v.get("type")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string())
        });
        let cmd_id: Option<String> = parsed_value.as_ref().and_then(|v| {
            v.get("id")
                .and_then(|id| id.as_str())
                .map(|s| s.to_string())
        });

        // Parse command (matching TS: command = parsed as RpcCommand)
        let command: RpcCommand = match serde_json::from_str(&line) {
            Ok(cmd) => cmd,
            Err(e) => {
                // Match TS: error(id, command.type, "Unknown command: ...") for unknown types,
                // or error(undefined, "parse", "Failed to parse command: ...") for invalid JSON
                let err = if let Some(ref ct) = cmd_type {
                    rpc_error(cmd_id, ct, format!("Unknown command: {ct}"))
                } else {
                    rpc_error(None, "parse", format!("Failed to parse command: {e}"))
                };
                let out = serialize_json_line(&err);
                let _ = output_tx.send(out);
                continue;
            }
        };

        // Handle command
        let response = handle_command(command, &session, &model_registry, &mut handler_state).await;

        // Re-subscribe events after a session replacement (matching TS
        // rebindSession which re-subscribes after new_session/switch_session).
        if let Some(RpcOutput::Response { command, .. }) = &response {
            if command == "new_session" || command == "switch_session" {
                session_event_handle.unsubscribe();
                session_event_handle = subscribe_events(session.as_ref());
            }
        }

        // Write synchronous response through the shared output channel
        if let Some(output) = response {
            let out = serialize_json_line(&output);
            let _ = output_tx.send(out);
        }

        if handler_state.shutdown_requested {
            if session.is_streaming().await {
                // A prompt is running — wait for agent_settled to exit
                // (matching TS `checkShutdownRequested` on agent_settled).
                shutdown_requested.store(true, Ordering::SeqCst);
            } else {
                shutdown = true;
            }
        }
    }

    // Kill any background processes left running by bash commands (matching
    // TS interactive-mode shutdown which calls `killTrackedDetachedChildren()`).
    crate::utils::shell::kill_tracked_detached_children();
    // 对齐 TS `runtimeHost.dispose()`：退出前给扩展发
    // `session_shutdown(reason="quit")`。
    session.dispatch_shutdown("quit", None).await;
    session.dispose_inner().await;
    0
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use pi_agent_core::pi_ai_types::{AssistantMessage, AssistantMessageEvent, StopReason, Usage};

    fn sample_assistant_message() -> AssistantMessage {
        AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-completions".into(),
            provider: "openai".into(),
            model: "gpt-5.5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            deferred: None,
            timestamp: 0,
        }
    }

    /// The RPC wire format must match the TS `AgentSessionEvent` shape:
    /// a `type`-discriminated union with camelCase fields (TS
    /// `packages/coding-agent/src/core/agent-session.ts` + `modes/json-event.ts`).
    #[test]
    fn event_wire_format_matches_ts() {
        // unit variant -> {"type":"agent_start"}
        let e = AgentSessionEvent::AgentStart;
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"type":"agent_start"}"#
        );

        // message_update -> type tag + camelCase fields
        let am = sample_assistant_message();
        let e2 = AgentSessionEvent::MessageUpdate {
            message: serde_json::from_value(serde_json::json!({
                "role":"assistant","content":[],"api":"openai-completions","provider":"openai",
                "model":"gpt-5.5","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,
                "cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0}},
                "stopReason":"stop","timestamp":0
            }))
            .unwrap(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".into(),
                partial: std::sync::Arc::new(am),
            },
        };
        let v = serde_json::to_value(&e2).unwrap();
        assert_eq!(v["type"], "message_update");
        assert_eq!(v["assistantMessageEvent"]["type"], "text_delta");
        assert_eq!(v["assistantMessageEvent"]["contentIndex"], 0);
        assert_eq!(v["assistantMessageEvent"]["delta"], "hi");

        // tool_execution_start -> camelCase fields
        let e3 = AgentSessionEvent::ToolExecutionStart {
            tool_call_id: "t1".into(),
            tool_name: "read".into(),
            args: serde_json::json!({"path": "a.txt"}),
        };
        let v3 = serde_json::to_value(&e3).unwrap();
        assert_eq!(v3["type"], "tool_execution_start");
        assert_eq!(v3["toolCallId"], "t1");
        assert_eq!(v3["toolName"], "read");
        assert_eq!(v3["args"]["path"], "a.txt");

        // compaction_end -> camelCase fields (willRetry/errorMessage)
        let e4 = AgentSessionEvent::CompactionEnd {
            reason: crate::core::agent_session::CompactionReason::Manual,
            result: None,
            aborted: false,
            will_retry: false,
            error_message: None,
        };
        let v4 = serde_json::to_value(&e4).unwrap();
        assert_eq!(v4["type"], "compaction_end");
        assert!(
            v4.get("willRetry").is_some(),
            "compaction_end must use willRetry"
        );
        assert!(v4.get("will_retry").is_none());
        assert!(
            v4.get("errorMessage").is_some(),
            "compaction_end must use errorMessage"
        );
    }

    /// `to_json_event` mirrors TS 0.84 `toJsonEvent()`: `message_update` is
    /// delta-only on the wire — the cumulative `message` snapshot and the
    /// `assistantMessageEvent.partial` snapshot are stripped, cumulative
    /// `usage` is preserved.
    #[test]
    fn to_json_event_strips_partial() {
        let am = sample_assistant_message();
        let e = AgentSessionEvent::MessageUpdate {
            message: serde_json::from_value(serde_json::json!({
                "role":"assistant","content":[],"api":"openai-completions","provider":"openai",
                "model":"gpt-5.5","usage":{"input":10,"output":5,"cacheRead":2,"cacheWrite":0,
                "cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},
                "stopReason":"stop","timestamp":0
            }))
            .unwrap(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".into(),
                partial: std::sync::Arc::new(am),
            },
        };
        let v = to_json_event(&e);
        assert_eq!(v["type"], "message_update");
        assert!(
            v.get("message").is_none(),
            "cumulative message must be stripped on the wire (TS 0.84)"
        );
        assert_eq!(v["usage"]["input"], 10, "cumulative usage is preserved");
        assert!(
            v["assistantMessageEvent"].get("partial").is_none(),
            "partial must be stripped on the wire (TS toJsonEvent)"
        );
        assert_eq!(v["assistantMessageEvent"]["delta"], "hi");
    }
}
