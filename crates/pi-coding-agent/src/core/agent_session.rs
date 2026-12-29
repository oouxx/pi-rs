use pi_agent_core::agent::Agent;
use pi_agent_core::pi_ai_types::{ContentBlock, Model, ThinkingLevel};
use pi_agent_core::types::{
    AfterToolCallFn, AgentEvent, AgentMessage, AgentState, BeforeToolCallFn, ConvertToLlmFn,
    QueueMode, StreamFn, TransformContextFn,
};
use std::sync::Arc;

use crate::core::compaction::CompactionResult;
use crate::core::compaction::CompactionSettings;
use crate::core::context_usage::ContextUsage;
use crate::core::extensions::{ExtensionContext, ExtensionRegistry, ToolDefinition};
use crate::core::messages;
use crate::core::model_registry::ModelRegistry;
use crate::core::resource_loader::{LoadedResources, ResourceLoader};
use crate::core::session_manager::SessionEntry;
use crate::core::session_manager::SessionManager;
use crate::core::system_prompt::{self, ContextFile, SkillInfo};
use crate::core::tools;
use pi_agent_core::pi_ai_types::AssistantMessageEvent;
use tokio::sync::Notify;

// ============================================================================
// Types
// ============================================================================

/// Abort handler called when the session is aborted.
pub type AbortHandler = Box<dyn Fn() + Send + Sync>;
/// Shutdown handler called when the session is disposed.
pub type ShutdownHandler = Box<dyn Fn() + Send + Sync>;
/// Error listener for extension errors.
/// An error raised by an extension, matching TS `ExtensionError`.
#[derive(Debug, Clone)]
pub struct ExtensionError {
    /// Path of the extension that raised the error.
    pub extension_path: String,
    /// The extension event that was being handled (e.g. "tool_call").
    pub event: String,
    /// Error message.
    pub error: String,
}

/// Listener for extension errors, matching TS `bindExtensions({ onError })`.
pub type ErrorListener = Box<dyn Fn(&ExtensionError) + Send + Sync>;

/// The future a stream function returns.
type StreamFnFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    pi_agent_core::pi_ai_types::StreamResponse,
                    Box<dyn std::error::Error + Send + Sync>,
                >,
            > + Send,
    >,
>;

/// Shares the prompt cache warmer with the request wrapper installed on the
/// agent, which is built before the warmer exists.
#[derive(Clone)]
struct CacheWarmerSlot {
    /// The warmer itself.
    warmer: Arc<tokio::sync::Mutex<crate::core::cache_warmer::CacheWarmer>>,
    /// Session id whose requests restart warming; other routing ids (compaction
    /// and summaries) must not replace the entry.
    session_id: String,
}

/// Shared handle to the bound error listener, so long-lived closures installed
/// on the agent can report extension errors without borrowing the session.
pub type ErrorListenerHandle = Arc<std::sync::Mutex<Option<ErrorListener>>>;

/// A run requested from an `agent_settled` handler. TS stores thunks
/// (`_deferredSettledActions`); Rust stores the arguments, because the callers
/// are `'static` closures that cannot borrow a stored `&self`.
#[derive(Clone)]
pub enum DeferredSettledAction {
    /// TS `() => this.prompt(text, options)`.
    Prompt {
        /// Prompt text, replayed verbatim.
        text: String,
        /// Prompt options, replayed verbatim.
        options: Option<PromptOptions>,
    },
    /// TS `() => this._runAgentPrompt(appMessage)`: the custom-message entry is
    /// appended when the action replays, not when it is queued.
    CustomTurn {
        /// Custom message type recorded on the session entry.
        custom_type: String,
        /// The custom message to append and run.
        message: AgentMessage,
    },
}

/// Report to a bound error listener (TS `ExtensionRunner.emitError`); no-op
/// when none is bound.
fn emit_to_error_listener(
    handle: &ErrorListenerHandle,
    extension_path: &str,
    event: &str,
    error: &str,
) {
    if let Some(listener) = handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        listener(&ExtensionError {
            extension_path: extension_path.to_string(),
            event: event.to_string(),
            error: error.to_string(),
        });
    }
}

/// Append a custom message entry, refresh the provider context from the
/// session projection, then publish `message_start` / `message_end`
/// (TS `_appendCustomMessage`).
async fn append_custom_message(
    session_manager: &Arc<std::sync::Mutex<crate::core::session_manager::SessionManager>>,
    listeners: &Arc<std::sync::Mutex<SessionListenerRegistry>>,
    agent: &Arc<pi_agent_core::agent::Agent>,
    message: AgentMessage,
) {
    let AgentMessage::Custom {
        custom_type,
        display,
        details,
        ..
    } = &message
    else {
        return;
    };
    session_manager
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .append_custom_message_entry(
            custom_type,
            serde_json::to_value(&message).unwrap_or_default(),
            *display,
            details.clone(),
        );
    let messages = session_manager
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .build_projected_context_messages();
    agent.set_initial_messages(messages).await;
    emit_session_event(
        listeners,
        AgentSessionEvent::MessageStart {
            message: message.clone(),
        },
    );
    emit_session_event(listeners, AgentSessionEvent::MessageEnd { message });
}

/// Append every queued custom message (TS `_flushPendingCustomMessages`).
async fn flush_pending_custom_messages(
    pending: &Arc<std::sync::Mutex<Vec<AgentMessage>>>,
    session_manager: &Arc<std::sync::Mutex<crate::core::session_manager::SessionManager>>,
    listeners: &Arc<std::sync::Mutex<SessionListenerRegistry>>,
    agent: &Arc<pi_agent_core::agent::Agent>,
) {
    let messages = {
        let mut queue = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *queue)
    };
    for message in messages {
        append_custom_message(session_manager, listeners, agent, message).await;
    }
}

/// Session-level event listeners, addressed by monotonic id.
///
/// Unsubscribing removes the entry (instead of leaving a no-op tombstone and a
/// growing `Vec`), so repeated subscribe/unsubscribe cycles — every ACP prompt,
/// every RPC session switch — do not accumulate slots.
#[derive(Default)]
struct SessionListenerRegistry {
    next_id: u64,
    listeners: Vec<(u64, AgentSessionEventListener)>,
}

impl SessionListenerRegistry {
    fn subscribe(&mut self, listener: AgentSessionEventListener) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.listeners.push((id, listener));
        id
    }

    fn unsubscribe(&mut self, id: u64) {
        self.listeners.retain(|(listener_id, _)| *listener_id != id);
    }

    fn iter(&self) -> impl Iterator<Item = &AgentSessionEventListener> {
        self.listeners.iter().map(|(_, listener)| listener)
    }

    fn clear(&mut self) {
        self.listeners.clear();
    }
}

/// Publishes a session event to every bound listener.
fn notify_session_listeners(batch: Vec<AgentSessionEventListener>, event: AgentSessionEvent) {
    let total = batch.len();
    let mut pending = Some(event);
    for (idx, listener) in batch.into_iter().enumerate() {
        let ev = if idx + 1 == total {
            match pending.take() {
                Some(e) => e,
                None => break,
            }
        } else {
            match pending.as_ref() {
                Some(e) => e.clone(),
                None => break,
            }
        };
        listener(ev);
    }
}

/// 被中断的工具调用补上的错误结果文本。
pub const INTERRUPTED_TOOL_RESULT_TEXT: &str =
    "Tool execution was interrupted: the process stopped before this tool returned a result.";

/// transcript 里一条没等到结果的工具调用。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingToolCall {
    pub id: String,
    pub name: String,
}

/// transcript 里未完成的 run 状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRunState {
    /// 没等到工具结果的调用（崩溃发生在工具执行中）。
    pub dangling_tool_calls: Vec<PendingToolCall>,
    /// 上下文末尾需要继续请求模型（停在用户消息或工具结果上）。
    pub needs_continuation: bool,
}

impl PendingRunState {
    /// 是否存在需要恢复的未完成工作。
    #[must_use]
    pub fn has_pending_work(&self) -> bool {
        !self.dangling_tool_calls.is_empty() || self.needs_continuation
    }
}

/// [`AgentSession::resume_pending`] 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeReport {
    /// 被补上 error 结果的悬空工具调用。
    pub repaired_tool_calls: Vec<PendingToolCall>,
    /// 是否接着把 run 跑到了 settled。
    pub continued: bool,
}

/// 从 transcript 推断未完成的 run：最后一条 assistant 请求的工具调用里没有
/// 对应 `toolResult` 的就是悬空的；末尾停在用户消息/工具结果上则需要继续。
fn pending_run_state_from_messages(messages: &[AgentMessage]) -> PendingRunState {
    let Some(assistant_index) = messages
        .iter()
        .rposition(|m| matches!(m, AgentMessage::Assistant { .. }))
    else {
        return PendingRunState {
            dangling_tool_calls: Vec::new(),
            needs_continuation: matches!(
                messages.last(),
                Some(AgentMessage::User { .. } | AgentMessage::ToolResult { .. })
            ),
        };
    };

    let calls: Vec<PendingToolCall> = match &messages[assistant_index] {
        AgentMessage::Assistant { content, .. } => content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall { id, name, .. } => Some(PendingToolCall {
                    id: id.clone(),
                    name: name.clone(),
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let answered: std::collections::HashSet<&str> = messages[assistant_index + 1..]
        .iter()
        .filter_map(|m| match m {
            AgentMessage::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    let dangling_tool_calls: Vec<PendingToolCall> = calls
        .into_iter()
        .filter(|call| !answered.contains(call.id.as_str()))
        .collect();
    PendingRunState {
        dangling_tool_calls,
        needs_continuation: matches!(
            messages.last(),
            Some(AgentMessage::User { .. } | AgentMessage::ToolResult { .. })
        ),
    }
}

/// 把会话投影里的消息 JSON 反序列化成 `AgentMessage`。
///
/// 投影允许 `content` 是纯字符串（压缩摘要、branch 摘要、交接说明、
/// 文本型 custom message），而 `AgentMessage::User` 要的是内容块数组；
/// 不归一化的话这些消息会在恢复会话时被默默丢掉。
fn agent_message_from_projection(mut value: serde_json::Value) -> Option<AgentMessage> {
    let role = value.get("role").and_then(|r| r.as_str()).unwrap_or("");
    if role == "user" {
        if let Some(text) = value.get("content").and_then(|c| c.as_str()) {
            let text = text.to_string();
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "content".to_string(),
                    serde_json::json!([{"type": "text", "text": text}]),
                );
            }
        }
    }
    // `AgentMessage::User` 带 `timestamp` 字段，投影里的摘要/交接消息可以
    // 不带（对齐 TS `buildSessionContext` 的消息形状），缺失时补 0。
    if value.get("timestamp").is_none() {
        if let Some(object) = value.as_object_mut() {
            object.insert("timestamp".to_string(), serde_json::json!(0));
        }
    }
    serde_json::from_value(value).ok()
}

/// 构造 `queue_update` 事件：同时带 TS 兼容的纯文本数组与带稳定 id 的项。
fn queue_update_event(
    steering: &[PendingQueueItem],
    follow_up: &[PendingQueueItem],
) -> AgentSessionEvent {
    AgentSessionEvent::QueueUpdate {
        steering: steering.iter().map(|item| item.text.clone()).collect(),
        follow_up: follow_up.iter().map(|item| item.text.clone()).collect(),
        steering_items: steering.to_vec(),
        follow_up_items: follow_up.to_vec(),
    }
}

/// 从一条消息里拼出文本内容（撤回未经过镜像的队列项时用）。
fn agent_message_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::User { content, .. } => content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn emit_session_event(
    listeners: &Arc<std::sync::Mutex<SessionListenerRegistry>>,
    event: AgentSessionEvent,
) {
    let batch = {
        let listeners = listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.iter().cloned().collect::<Vec<_>>()
    };
    notify_session_listeners(batch, event);
}

/// Report a boundary handler that asked to continue without a runnable model
/// context (TS `_reportInvalidBoundaryContinuation`).
fn report_invalid_boundary_continuation(handle: &ErrorListenerHandle, event: &str) {
    emit_to_error_listener(
        handle,
        "<boundary>",
        event,
        &format!("{event} requested continuation without runnable model context"),
    );
}

/// Output-chunk callback for `execute_bash` (not an error listener).
pub type ChunkCallback = Box<dyn Fn(&str) + Send + Sync>;
/// Send a custom message (bound to this session).
/// A custom message sent by an extension, matching TS `CustomMessage`.
#[derive(Debug, Clone)]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: Vec<ContentBlock>,
    pub display: Option<bool>,
    pub details: Option<serde_json::Value>,
}

/// Send a custom message (bound to this session), matching TS
/// `sendMessage(message, options)`.
pub type SendMessageFn = Box<dyn Fn(CustomMessage, Option<CustomMessageOptions>) + Send + Sync>;
/// Send a user message (bound to this session).
pub type SendUserMessageFn = Box<dyn Fn(String, Option<SendUserMessageOptions>) + Send + Sync>;
/// Extension hook: transform the provider request payload.
pub type PayloadHookFn = Arc<
    dyn Fn(
            serde_json::Value,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<serde_json::Value>> + Send>>
        + Send
        + Sync,
>;
/// Extension hook: transform provider request headers.
pub type HeadersHookFn = Arc<
    dyn Fn(
            std::collections::HashMap<String, String>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::collections::HashMap<String, String>> + Send>,
        > + Send
        + Sync,
>;
/// Extension hook: observe provider response status/headers.
pub type ProviderResponseHookFn =
    Arc<dyn Fn(u16, std::collections::HashMap<String, String>) + Send + Sync>;
/// Agent event listener: `(event, signal) -> Future<()>`.
pub type AgentEventListener = Arc<
    dyn Fn(
            AgentEvent,
            Option<tokio::sync::watch::Receiver<bool>>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;
/// Tool execute closure for custom/extension tools.
pub type ToolExecuteFn = Arc<
    dyn Fn(
            String,
            serde_json::Value,
            Option<tokio::sync::watch::Receiver<bool>>,
            Option<
                Arc<dyn Fn(pi_agent_core::types::AgentToolResult<serde_json::Value>) + Send + Sync>,
            >,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            pi_agent_core::types::AgentToolResult<serde_json::Value>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// Configuration for creating an AgentSession.
/// Matches the original TypeScript AgentSessionConfig interface.
/// Future returned by the built-in `tool_search` executor.
type ToolSearchFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    pi_agent_core::types::AgentToolResult<serde_json::Value>,
                    Box<dyn std::error::Error + Send + Sync>,
                >,
            > + Send,
    >,
>;

pub struct AgentSessionConfig {
    pub cwd: String,
    /// Agent configuration directory used for trust/auth/runtime extension
    /// state. Must be the same directory used to build `settings_manager`.
    pub agent_dir: String,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub custom_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub selected_tools: Option<Vec<String>>,
    pub tool_snippets: Option<std::collections::HashMap<String, String>>,
    pub prompt_guidelines: Option<Vec<String>>,
    pub context_files: Vec<ContextFile>,
    pub skills: Vec<SkillInfo>,
    pub session_name: Option<String>,
    pub stream_fn: Option<StreamFn>,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub initial_active_tool_names: Option<Vec<String>>,
    /// Whether the initial tool set came from the `defaultTools` setting (no
    /// explicit `--tools` allowlist and no `--no-tools`). When true, `reload()`
    /// activates tools newly added to the setting (matching TS
    /// `usesDefaultTools`).
    pub uses_default_tools: bool,
    pub allowed_tool_names: Option<Vec<String>>,
    pub excluded_tool_names: Option<Vec<String>>,
    /// Extension registry (Rust native extensions).
    pub extension_registry: Option<std::sync::Arc<ExtensionRegistry>>,
    /// Explicit project-trust decision (`--trust` / `--no-trust`).
    pub trust_override: Option<bool>,
    /// `--default-trust` policy override (pi-rs CLI extension; TS has no such
    /// flag). When set it replaces the `defaultProjectTrust` settings value for
    /// this session; `None` = fall back to settings.
    pub default_project_trust: Option<crate::core::project_trust::DefaultProjectTrust>,
    /// Why this session was created (`startup` / `reload` / `new` / `resume` /
    /// `fork`). Used for the `resources_discover` payload, matching TS
    /// `_sessionStartEvent.reason === "reload" ? "reload" : "startup"`.
    pub session_start_reason: String,
    /// 扩展 UI 上下文（RPC/ACP/未来 GUI 通过 `extension_ui_request` 协议
    /// 消费；None = 无 UI 客户端，notify 落 stderr、dialog 返回默认）。
    pub ui_context: Option<crate::core::extensions::ExtensionUIContext>,
    /// Loaded resources (skills, extensions, prompt templates).
    /// Resource loader for extensions, skills, prompts, themes, context files,
    /// and system prompt. Matches TS `AgentSessionConfig.resourceLoader`;
    /// retained so `reload()` can rescan from disk.
    pub resource_loader: Option<Box<dyn ResourceLoader>>,
    /// Custom tool definitions injected by the caller (e.g. trading tools).
    /// The SDK creates stub DynTool entries from these definitions.
    /// Call `agent.add_tools()` after session creation to replace stubs
    /// with real execute implementations.
    pub custom_tools: Option<Vec<ToolDefinition>>,
    /// Per-tool options (e.g. bash default timeout). `None` = defaults.
    pub tools_options: Option<tools::ToolsOptions>,
    /// Shared state snapshot for JS extension read-actions (getActiveTools,
    /// getSessionName, ...). Refreshed at drain points.
    pub extension_state_view:
        Option<Arc<std::sync::Mutex<crate::core::extensions::action_bus::ExtensionStateView>>>,
    /// Receiver for JS extension write-actions (sendMessage, setModel, ...),
    /// drained at turn boundaries.
    pub extension_action_rx: Option<
        tokio::sync::mpsc::UnboundedReceiver<crate::core::extensions::action_bus::ExtensionAction>,
    >,
}

/// Options for AgentSession.prompt().
/// Matches the original TypeScript PromptOptions interface.
/// Options for send_custom_message(), matching TS sendCustomMessage() options.
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageOptions {
    /// Whether to trigger a turn after sending the message.
    #[serde(default)]
    pub trigger_turn: bool,
    /// Delivery mode when streaming: "steer", "followUp", or "nextTurn".
    #[serde(default)]
    pub deliver_as: Option<String>,
}

/// Options for send_user_message(), matching TS sendUserMessage() options.
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendUserMessageOptions {
    /// Delivery mode when streaming: "steer" or "followUp".
    #[serde(default)]
    pub deliver_as: Option<String>,
}

/// Options for prompt(), matching TS PromptOptions interface.
#[derive(Clone, Default)]
pub struct PromptOptions {
    /// Whether to expand file-based prompt templates (default: true).
    pub expand_prompt_templates: Option<bool>,
    /// Image attachments.
    pub images: Option<Vec<ContentBlock>>,
    /// When streaming, how to queue the message: "steer" (interrupt) or "followUp" (wait).
    pub streaming_behavior: Option<String>,
    /// Source of input for extension input event handlers. Defaults to "interactive".
    pub source: Option<String>,
    /// Internal hook used by RPC mode to observe prompt preflight acceptance
    /// or rejection (matching TS `PromptOptions.preflightResult`). Called with
    /// `true` when the prompt is accepted (queued or about to run), `false`
    /// when a preflight check rejects it.
    pub preflight_result: Option<Arc<dyn Fn(bool) + Send + Sync>>,
}

/// Extension bindings for bind_extensions(), matching TS ExtensionBindings interface.
/// In the current Rust architecture, extensions are registered at construction time,
/// so most fields are informational. The struct is kept for API compatibility.
#[derive(Default)]
pub struct ExtensionBindings {
    /// UI context for extension notifications/confirmations.
    pub ui_context: Option<crate::core::extensions::ExtensionUIContext>,
    /// Extension mode ("tui", "rpc", "json", "print").
    pub mode: Option<String>,
    /// Abort handler called when the session is aborted.
    pub abort_handler: Option<AbortHandler>,
    /// Shutdown handler called when the session is disposed.
    pub shutdown_handler: Option<ShutdownHandler>,
    /// Error listener for extension errors.
    pub on_error: Option<ErrorListener>,
}

/// Replaced session context for create_replaced_session_context(),
/// matching TS ReplacedSessionContext interface.
pub struct ReplacedSessionContext {
    /// Send a custom message (bound to this session).
    pub send_message: Option<SendMessageFn>,
    /// Send a user message (bound to this session).
    pub send_user_message: Option<SendUserMessageFn>,
}

/// Session statistics for /session command.
/// Matches the original TypeScript SessionStats interface.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SessionStats {
    pub session_file: Option<String>,
    pub session_id: String,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub tokens: TokenUsage,
    pub cost: f64,
    #[serde(skip)]
    pub context_usage: Option<ContextUsage>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
}

// ============================================================================
// AgentSessionEvent — Session-level events for UI layer
// ============================================================================

/// Reason for compaction, matching TS `"manual" | "threshold" | "overflow"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

impl std::fmt::Display for CompactionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactionReason::Manual => write!(f, "manual"),
            CompactionReason::Threshold => write!(f, "threshold"),
            CompactionReason::Overflow => write!(f, "overflow"),
        }
    }
}

/// Session-specific events that extend the core AgentEvent.
/// Matches the original TypeScript AgentSessionEvent type.
///
/// Serialized as a `type`-discriminated union, matching the TS
/// `AgentSessionEvent` shape on the RPC/JSON wire (`{"type": "message_update", ...}`).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum AgentSessionEvent {
    // ── Passthrough from AgentEvent (all variants except AgentEnd) ──
    AgentStart,
    TurnStart,
    #[serde(rename_all = "camelCase")]
    TurnEnd {
        message: AgentMessage,
        tool_results: Vec<AgentMessage>,
    },
    MessageStart {
        message: AgentMessage,
    },
    #[serde(rename_all = "camelCase")]
    MessageUpdate {
        message: AgentMessage,
        assistant_message_event: AssistantMessageEvent,
    },
    MessageEnd {
        message: AgentMessage,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        partial_result: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: serde_json::Value,
        is_error: bool,
    },
    // ── AgentEnd with willRetry ──
    #[serde(rename_all = "camelCase")]
    AgentEnd {
        messages: Vec<AgentMessage>,
        will_retry: bool,
    },
    // ── Session-specific events ──
    AgentSettled,
    /// 新上下文已开启（pi-rs 扩展，见 [`AgentSession::reset_context`]）。
    /// `note` 是已写入新上下文的交接说明。
    #[serde(rename_all = "camelCase")]
    ContextReset {
        note: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    QueueUpdate {
        /// 队列文本（对齐 TS `queue_update` 的 `steering` / `followUp`）。
        steering: Vec<String>,
        follow_up: Vec<String>,
        /// 带稳定 id 的队列项（pi-rs 扩展）：UI 用 `id` 调
        /// [`AgentSession::withdraw_queued`] 撤回单条。
        steering_items: Vec<PendingQueueItem>,
        follow_up_items: Vec<PendingQueueItem>,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    EntryAppended {
        entry: SessionEntry,
    },
    SessionInfoChanged {
        name: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ModelSelect {
        model: String,
        previous_model: Option<String>,
        source: String,
    },
    ThinkingLevelChanged {
        level: String,
    },
    #[serde(rename_all = "camelCase")]
    CompactionEnd {
        reason: CompactionReason,
        result: Option<CompactionResult>,
        aborted: bool,
        will_retry: bool,
        error_message: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    /// Emitted before the backoff sleep of a compaction/branch-summary retry
    /// (match TS `summarization_retry_scheduled`).
    #[serde(rename_all = "camelCase")]
    SummarizationRetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    /// Emitted after the backoff sleep, immediately before the retried
    /// summarization call starts (match TS `summarization_retry_attempt_start`).
    #[serde(rename_all = "camelCase")]
    SummarizationRetryAttemptStart {
        source: String,
        reason: Option<String>,
    },
    /// Emitted once when the summarization retry loop ends
    /// (match TS `summarization_retry_finished`).
    #[serde(rename_all = "camelCase")]
    SummarizationRetryFinished {},
    /// Streamed output delta from a direct bash execution, correlated with the
    /// request id (match TS `bash_execution_update`, #6971).
    #[serde(rename_all = "camelCase")]
    BashExecutionUpdate {
        id: Option<String>,
        delta: String,
    },
}

/// Listener function for agent session events.
pub type AgentSessionEventListener = Arc<dyn Fn(AgentSessionEvent) + Send + Sync>;

/// 队列里的一条待发送输入：稳定 id + 文本。
///
/// `id` 由 [`Agent`]（pi-agent-core）在入队时分配，入队到发送/撤回前不变，
/// 是排队 chips 上“× 撤回”和 Stop 后回填草稿的句柄。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingQueueItem {
    pub id: String,
    pub text: String,
}

/// 队列镜像句柄（与 [`AgentSession`] 的 steering/follow-up 镜像共享同一
/// Arc），供 TUI 按键时刻无锁入队。
pub type QueueMirrorHandle = Arc<std::sync::Mutex<Vec<PendingQueueItem>>>;

/// 无锁压缩中止句柄（对齐 TS `session.abortCompaction()`）：压缩运行在持有
/// session tokio 锁的后台任务里，经命令通道中止会排在锁后面永远执行不到；
/// 句柄只碰 std Mutex + watch sender，TUI Esc 可即时中止。字段与
/// [`AgentSession`] 的 `compaction_abort` / `auto_compaction_abort` 共享同一
/// Arc，句柄中止即会话中止。
#[derive(Clone, Default)]
pub struct CompactionAbortHandle {
    compaction: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    auto_compaction: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

impl CompactionAbortHandle {
    /// Cancel in-progress compaction (manual or auto), matching TS abortCompaction().
    pub fn abort(&self) {
        if let Some(sender) = self
            .compaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
        if let Some(sender) = self
            .auto_compaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
    }
}

/// 无锁重试中止句柄（对齐 TS `session.abortRetry()`）：重试退避运行在持有
/// session tokio 锁的任务里，经命令通道中止会排在锁后面；句柄只碰 std
/// Mutex + watch sender，TUI Esc 可即时中止。中止时 `_prepare_retry` 的
/// watch 分支会发出 `AutoRetryEnd(success=false)` 清理 UI。
#[derive(Clone, Default)]
pub struct RetryAbortHandle {
    retry: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

impl RetryAbortHandle {
    /// Cancel in-progress retry backoff, matching TS abortRetry().
    pub fn abort(&self) {
        if let Some(sender) = self
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
    }
}

/// Handle returned by [`AgentSession::subscribe_session_events`].
/// Call `unsubscribe()` to stop receiving events.
pub struct SessionEventUnsubscribeHandle {
    listeners: Arc<std::sync::Mutex<SessionListenerRegistry>>,
    id: u64,
}

impl SessionEventUnsubscribeHandle {
    /// Remove the listener. After this call the listener will no longer receive events.
    pub fn unsubscribe(self) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.unsubscribe(self.id);
    }
}

// ============================================================================
// AgentSession
// ============================================================================

#[allow(clippy::type_complexity)]
/// One-shot readiness wait before the first prompt (MCP direct tools).
pub type PrePromptWait = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

pub struct AgentSession {
    agent: Arc<Agent>,
    session_manager: Arc<std::sync::Mutex<SessionManager>>,
    settings_manager: Arc<std::sync::Mutex<crate::core::settings_manager::SettingsManager>>,
    model_registry: ModelRegistry,
    /// Shared compaction settings. Locked so `get_compaction_settings` /
    /// `set_compaction_settings` are `&self` — the ACP session task shares
    /// the session with in-flight prompt turns via `Arc<AgentSession>`.
    compaction_settings: Arc<std::sync::Mutex<CompactionSettings>>,
    cwd: String,
    scoped_models: Vec<(Model, Option<ThinkingLevel>)>,
    initial_active_tool_names: Vec<String>,
    /// Whether the initial tool set came from the `defaultTools` setting; makes
    /// `reload()` activate tools newly added to it (TS `_usesDefaultTools`).
    uses_default_tools: bool,
    allowed_tool_names: Option<Vec<String>>,
    excluded_tool_names: Option<Vec<String>>,
    /// Extension registry (Rust native extensions).
    extension_registry: Option<Arc<ExtensionRegistry>>,
    /// Cached extension context for dispatch calls.
    ext_ctx: ExtensionContext,
    /// 实时扩展 UI 绑定（对齐 TS `ExtensionRunner.uiContext`，见
    /// `delegating_ui`）。interactive 模式在会话构造后通过
    /// `set_extension_ui_context` 换 UI；工具调用/钩子闭包捕获的上下文都
    /// 从这里的实时值读取，换绑后立即生效（否则扩展工具 notify 会一直走
    /// 构造期的默认 eprintln，打进 TUI 屏幕）。
    extension_ui_binding: Arc<std::sync::RwLock<crate::core::extensions::ExtensionUIContext>>,
    /// Full tool registry (all available tools, not just active ones),
    /// matching TS `_toolRegistry`. Used by `set_active_tools_by_name()`.
    tool_registry: Vec<Arc<pi_agent_core::types::DynTool>>,
    /// Tools added after session construction (MCP `tools/list_changed`).
    runtime_tools: Arc<crate::core::runtime_tools::RuntimeToolManager>,
    /// MCP connections owned by this session, exposed to the `/mcp` manager
    /// so it shows and acts on the session's real connections.
    #[cfg(feature = "mcp")]
    mcp_connections: Arc<std::sync::Mutex<Vec<crate::core::mcp_runtime::McpServerConnection>>>,
    /// One-shot wait before the first prompt (ACP direct MCP tools).
    pre_prompt_wait: std::sync::Mutex<Option<PrePromptWait>>,
    /// Tool definitions registry, matching TS `_toolDefinitions` (used by
    /// getAllTools / getToolDefinition). Populated from custom_tools and
    /// extension tools at construction time.
    tool_definitions: std::collections::HashMap<String, crate::core::extensions::ToolDefinition>,
    /// Resource loader owning skills, prompt templates, context files and
    /// system prompt, matching TS `_resourceLoader`. `reload()` rescans disk
    /// through this instance.
    resource_loader: std::sync::Mutex<Option<Box<dyn ResourceLoader>>>,
    /// System-prompt build options (without the selected-tool list, which
    /// changes with the active tool set). Saved at construction so
    /// `set_active_tools_by_name` can rebuild the prompt (matching TS
    /// `_rebuildSystemPrompt`).
    system_prompt_options: Option<system_prompt::BuildSystemPromptOptions>,
    /// The base system prompt (before per-turn extension modifications),
    /// matching TS `_baseSystemPrompt`. Rebuilt when the active tool set
    /// changes; `before_agent_start` dispatches against it so extension
    /// modifications don't accumulate across turns (matching TS which passes
    /// `this._baseSystemPrompt`).
    base_system_prompt: Arc<std::sync::Mutex<String>>,
    /// Extension-contributed resource paths from `resources_discover` event.
    /// These are collected at session start and can be applied to the resource loader
    /// on session reload via `extend_resources()`.
    extension_resource_paths: Option<crate::core::resource_loader::ResourceExtensionPaths>,
    /// Why this session was created (`startup` / `reload` / `new` / `resume` /
    /// `fork`); drives the `resources_discover` reason.
    session_start_reason: String,
    /// Pending bash execution results queued while agent is streaming,
    /// matching TS `_pendingBashMessages`.
    pending_bash_messages: std::sync::Mutex<Vec<serde_json::Value>>,
    /// Shared state snapshot for JS extension read-actions, refreshed at
    /// drain points (turn boundaries).
    extension_state_view:
        Option<Arc<std::sync::Mutex<crate::core::extensions::action_bus::ExtensionStateView>>>,
    /// Receiver for JS extension write-actions, drained at turn boundaries.
    extension_action_rx: Option<
        Arc<
            std::sync::Mutex<
                tokio::sync::mpsc::UnboundedReceiver<
                    crate::core::extensions::action_bus::ExtensionAction,
                >,
            >,
        >,
    >,
    /// Extension error listener, matching TS `bindExtensions({ onError })`.
    /// Set via `bind_extensions()`; invoked when an extension raises an error.
    extension_error_listener: Arc<std::sync::Mutex<Option<ErrorListener>>>,
    /// Sync callback that invalidates the JS extension runtime (stale-ctx
    /// guard) when the session changes (new/fork/switch/reload). Set by the
    /// SDK; absent when no JS extension runtime is loaded.
    js_invalidator: Option<Arc<dyn Fn() + Send + Sync>>,
    // ── Event subscription state ──
    event_listeners: Arc<std::sync::Mutex<SessionListenerRegistry>>,
    /// Handle to the internal agent event subscription. Mutex so
    /// `_disconnect_from_agent` / `_reconnect_to_agent` (called from `&self`
    /// methods like `compact`) can swap it.
    _agent_subscription: Arc<std::sync::Mutex<Option<pi_agent_core::agent::UnsubscribeHandle>>>,
    /// Turn index for extension turn_start/turn_end events (matching TS
    /// `_turnIndex`).
    turn_index: Arc<std::sync::Mutex<u32>>,
    /// Whether the agent is currently processing a run.
    is_agent_run_active: Arc<std::sync::Mutex<bool>>,
    /// Set by `abort()` while a run is active (TS `_agentRunAbortRequested`).
    /// `run_settled_continuations` checks it before starting another run so an
    /// aborted session cannot silently continue through the follow-up queue.
    agent_run_abort_requested: Arc<std::sync::atomic::AtomicBool>,
    /// Whether `agent_settled` is being dispatched to extensions; runs
    /// requested meanwhile are deferred until every handler finished
    /// (matching TS `_isEmittingAgentSettled`).
    is_emitting_agent_settled: Arc<std::sync::Mutex<bool>>,
    /// Runs requested from `agent_settled` handlers (TS
    /// `_deferredSettledActions`).
    deferred_settled_actions: Arc<std::sync::Mutex<Vec<DeferredSettledAction>>>,
    /// Notifier for idle detection (wakes wait_for_idle callers).
    idle_notify: Arc<Notify>,
    /// Tracks pending steering messages for UI display. Removed when delivered.
    steering_messages: Arc<std::sync::Mutex<Vec<PendingQueueItem>>>,
    /// Tracks pending follow-up messages for UI display. Removed when delivered.
    follow_up_messages: Arc<std::sync::Mutex<Vec<PendingQueueItem>>>,
    /// Pending next-turn messages (custom messages queued for next prompt()),
    /// matching TS `_pendingNextTurnMessages`.
    pending_next_turn_messages: Arc<std::sync::Mutex<Vec<AgentMessage>>>,
    /// Custom messages queued while the agent was running: appending them then
    /// would land between an assistant tool call and its result, so they are
    /// flushed at the next safe boundary (matching TS `_pendingCustomMessages`).
    pending_custom_messages: Arc<std::sync::Mutex<Vec<AgentMessage>>>,
    /// Prompt cache warmer for session requests (TS `_cacheWarmer`).
    cache_warmer: Option<Arc<tokio::sync::Mutex<crate::core::cache_warmer::CacheWarmer>>>,
    /// Current retry attempt (0 if not retrying).
    retry_attempt: Arc<std::sync::Mutex<u32>>,
    /// Abort controller for retry backoff, matching TS `_retryAbortController`.
    retry_abort: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    /// Whether overflow recovery has been attempted in the current turn.
    overflow_recovery_attempted: Arc<std::sync::Mutex<bool>>,
    /// Last assistant message received, for auto-compaction and retry checks.
    last_assistant_message: Arc<std::sync::Mutex<Option<AgentMessage>>>,
    /// Abort controller for manual compaction.
    compaction_abort: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    /// Abort controller for auto-compaction.
    auto_compaction_abort: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    /// Abort controller for branch summarization.
    branch_summary_abort: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    /// Abort controller for bash execution, matching TS `_bashAbortController`.
    bash_abort: Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

/// 安装扩展 `RuntimeHandle` 的 `get_model` / `get_thinking_level` getter。
///
/// 两者都是同步闭包（`Fn() -> String`），而 `Agent::state()` 是 async，所以
/// 走 `Agent::try_state()` 读快照；拿不到快照（恰好写锁被持有）时回退到会话
/// 构造时的初始值。这样扩展（如 subagent 的模型/thinking 继承）在 `/model`、
/// `/thinking` 切换后读到的是**当前**值，对齐 TS 的 `ctx.model` /
/// `ctx.thinkingLevel`（此前是构造期一次性快照，切模型后仍把旧模型传给
/// 子 agent）。
fn install_ext_agent_state_getters(
    handle: &mut crate::core::extensions::RuntimeHandle,
    agent_ref: &Arc<std::sync::Mutex<Option<Arc<Agent>>>>,
    initial_model: &Model,
    initial_thinking_level: &str,
) {
    let fallback_model = format!("{}/{}", initial_model.provider, initial_model.id);
    let model_slot = Arc::clone(agent_ref);
    handle.get_model = std::sync::Arc::new(move || {
        model_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|agent| {
                agent.try_with_state(|state| format!("{}/{}", state.model.provider, state.model.id))
            })
            .unwrap_or_else(|| fallback_model.clone())
    });

    let fallback_level = initial_thinking_level.to_string();
    let level_slot = Arc::clone(agent_ref);
    handle.get_thinking_level = std::sync::Arc::new(move || {
        level_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|agent| agent.try_with_state(|state| state.thinking_level.clone()))
            .unwrap_or_else(|| fallback_level.clone())
    });
}

/// 无 UI 客户端（print/json 等）时的默认扩展 UI：notify 落 stderr，
/// dialog（confirm/select/input）返回默认值。
fn default_extension_ui() -> crate::core::extensions::ExtensionUIContext {
    crate::core::extensions::ExtensionUIContext {
        notify: std::sync::Arc::new(|msg, _level| eprintln!("[pi] {msg}")),
        ..crate::core::extensions::ExtensionUIContext::noop()
    }
}

/// 构造一个把每次调用都转发到 `binding` 中**当前** UI 的 `ExtensionUIContext`。
///
/// 对齐 TS `ExtensionRunner.createContext()`：TS 的 `ctx.ui` 是 getter
/// （`get ui() { return runner.uiContext; }`），interactive 模式在会话构造
/// **之后**经 `bindExtensions({ uiContext })` 换 UI，此后每次 dispatch
/// （工具调用/钩子/命令）都能读到新 UI。Rust 侧工具/钩子闭包在构造期就
/// 捕获了共享上下文，若 ui 是构造期快照，`set_extension_ui_context` 换 UI
/// 后扩展工具调用仍会走旧默认值（如 `eprintln!("[pi] ...")` 直接打进
/// TUI 备用屏幕/输入框）。这里让 `ctx.ui` 的每个方法调用时实时读取
/// `binding`，等价于 TS 的 getter 语义。
fn delegating_ui(
    binding: Arc<std::sync::RwLock<crate::core::extensions::ExtensionUIContext>>,
) -> crate::core::extensions::ExtensionUIContext {
    use crate::core::extensions::ExtensionUIContext;

    let notify = {
        let binding = Arc::clone(&binding);
        Arc::new(move |msg: &str, payload: &serde_json::Value| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.notify)(msg, payload);
        })
    };
    let set_status = {
        let binding = Arc::clone(&binding);
        Arc::new(move |key: &str, text: &str| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.set_status)(key, text);
        })
    };
    let confirm = {
        let binding = Arc::clone(&binding);
        Arc::new(move |title: &str, message: &serde_json::Value| -> bool {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.confirm)(title, message)
        })
    };
    let select = {
        let binding = Arc::clone(&binding);
        Arc::new(
            move |title: &str,
                  options: &[String],
                  opts: Option<&serde_json::Value>|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Option<String>> + Send>,
            > {
                let ui = binding
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let inner = ui.select.clone();
                // future 需 'static：把参数拷成 owned 再进 async 块。
                let title = title.to_string();
                let options = options.to_vec();
                let opts = opts.cloned();
                Box::pin(async move { inner(&title, &options, opts.as_ref()).await })
            },
        )
    };
    let input = {
        let binding = Arc::clone(&binding);
        Arc::new(
            move |title: &str,
                  initial: Option<&str>,
                  opts: Option<&serde_json::Value>|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Option<String>> + Send>,
            > {
                let ui = binding
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let inner = ui.input.clone();
                // 返回需 'static：把参数拷成 owned 再返回 async 块。
                let title = title.to_string();
                let initial = initial.map(str::to_owned);
                let opts = opts.cloned();
                Box::pin(async move { inner(&title, initial.as_deref(), opts.as_ref()).await })
            },
        )
    };
    let editor = {
        let binding = Arc::clone(&binding);
        Arc::new(
            move |title: &str,
                  prefill: Option<&str>|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Option<String>> + Send>,
            > {
                let ui = binding
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let inner = ui.editor.clone();
                let title = title.to_string();
                let prefill = prefill.map(str::to_owned);
                Box::pin(async move { inner(&title, prefill.as_deref()).await })
            },
        )
    };
    let set_widget = {
        let binding = Arc::clone(&binding);
        Arc::new(
            move |key: &str, items: Option<&[String]>, opts: Option<&serde_json::Value>| {
                let ui = binding
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (ui.set_widget)(key, items, opts);
            },
        )
    };
    let set_title = {
        let binding = Arc::clone(&binding);
        Arc::new(move |title: &str| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.set_title)(title);
        })
    };
    let set_editor_text = {
        let binding = Arc::clone(&binding);
        Arc::new(move |text: &str| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.set_editor_text)(text);
        })
    };
    let set_working_message = {
        let binding = Arc::clone(&binding);
        Arc::new(move |message: Option<&str>| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.set_working_message)(message);
        })
    };
    let set_working_visible = {
        let binding = Arc::clone(&binding);
        Arc::new(move |visible: bool| {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.set_working_visible)(visible);
        })
    };
    let get_editor_text = {
        let binding = Arc::clone(&binding);
        Arc::new(move || {
            let ui = binding
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ui.get_editor_text)()
        })
    };

    ExtensionUIContext {
        get_editor_text,
        set_working_visible,
        set_working_message,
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

impl AgentSession {
    pub async fn new(
        session_manager: SessionManager,
        settings_manager: crate::core::settings_manager::SettingsManager,
        model_registry: ModelRegistry,
        options: AgentSessionConfig,
    ) -> Self {
        // Shared with the agent's boundary hooks so they can report extension
        // errors without borrowing the session (still being constructed here).
        let extension_error_listener: ErrorListenerHandle = Arc::new(std::sync::Mutex::new(None));
        // Also read by the boundary hooks, which run before the session exists.
        let pending_custom_messages: Arc<std::sync::Mutex<Vec<AgentMessage>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        // The prompt cache warmer is built after the session exists (it needs
        // the session manager and registry), but the request wrapper installed
        // on the agent must be able to reach it: a slot bridges the two.
        let cache_warmer_slot: Arc<std::sync::Mutex<Option<CacheWarmerSlot>>> =
            Arc::new(std::sync::Mutex::new(None));
        // ── Extension context (needed early for extension tool dispatch) ──
        // 扩展可见的项目信任状态（对齐 TS `ctx.isProjectTrusted()`）：项目资源
        // 门控本身仍未实现（见 DEVIATIONS），这里只按 TS 的解析顺序算出"是否
        // 算已信任"——显式 override → 项目无需信任的资源 → 扩展决策 → 已存
        // 决策 → `defaultTrust` 策略；需要询问且当下无 UI 时保守取 false（TUI 里扩展
        // 会据此多问一次，正好是原版"未受信任项目"的分支）。
        // 注意：不传 extension_registry（其 project_trust 派发走 block_in_place，
        // 在 current_thread 运行时里会 panic）；扩展间的信任协作另有其道。
        let session_agent_dir = options.agent_dir.clone();
        let ext_agent_dir_for_trust = session_agent_dir.clone();
        let ext_trust_store =
            crate::core::trust_manager::ProjectTrustStore::new(&ext_agent_dir_for_trust);
        let ext_project_trusted = crate::core::project_trust::resolve_project_trusted(
            crate::core::project_trust::ResolveProjectTrustedOptions {
                cwd: &options.cwd,
                trust_store: &ext_trust_store,
                trust_override: options.trust_override,
                default_project_trust: options
                    .default_project_trust
                    .unwrap_or_else(|| settings_manager.get_default_project_trust().into()),
                project_trust_context: crate::core::project_trust::ProjectTrustContext::new(
                    &options.cwd,
                    options.ui_context.is_some(),
                ),
                extension_registry: None,
            },
        );
        // 构造期快照（Agent 尚未创建时作为 getter 的回退值）。
        let ext_initial_model = options.model.clone();
        let ext_initial_thinking_level = options.thinking_level.clone();
        let ext_agent_ref: Arc<std::sync::Mutex<Option<Arc<Agent>>>> =
            Arc::new(std::sync::Mutex::new(None));
        // RuntimeHandle 提供真实 cwd/agent_dir（noop() 返回空串，扩展 spawn
        // 子进程或写状态文件时会失败/落错位置）。
        let mut ext_runtime_handle = crate::core::extensions::RuntimeHandle::noop();
        let ext_cwd = options.cwd.clone();
        ext_runtime_handle.get_cwd = std::sync::Arc::new(move || ext_cwd.clone());
        let ext_agent_dir = session_agent_dir.clone();
        ext_runtime_handle.get_agent_dir = std::sync::Arc::new(move || ext_agent_dir.clone());
        install_ext_agent_state_getters(
            &mut ext_runtime_handle,
            &ext_agent_ref,
            &ext_initial_model,
            &ext_initial_thinking_level,
        );
        // Extensions can register providers (match TS `registerProvider`, #019e4ad68).
        crate::core::extensions::install_register_provider_hook(
            &mut ext_runtime_handle,
            model_registry.clone(),
        );
        // 实时 UI 绑定：构造期值等于 options.ui_context（或默认 eprintln），
        // interactive 模式之后通过 set_extension_ui_context 换绑；两个扩展
        // 上下文都从这里实时读取（对齐 TS runner.uiContext + getter）。
        let extension_ui_binding = Arc::new(std::sync::RwLock::new(
            options
                .ui_context
                .clone()
                .unwrap_or_else(default_extension_ui),
        ));
        let mut ext_ctx = ExtensionContext::new(
            options.cwd.clone(),
            false,
            delegating_ui(Arc::clone(&extension_ui_binding)),
            ext_runtime_handle,
        );
        ext_ctx.set_project_trusted(ext_project_trusted);
        // 对齐 TS `hasUI = uiContext !== noOpUIContext`：宿主传入真实 UI
        // context（interactive TUI、RPC/ACP 客户端）时就是 `true`。
        // 之前只在 `set_extension_ui_context`（interactive 换绑）里置位，
        // 导致 RPC/ACP 下扩展误以为没有 UI，subagent 的项目 agent 确认门
        // 被静默跳过。
        if options.ui_context.is_some() {
            ext_ctx.set_has_ui(true);
        }
        let shared_ext_ctx = Arc::new(ext_ctx);

        // ── Build tool list ──
        let tools_options = options.tools_options.clone().unwrap_or_default();
        let mut tool_list: Vec<pi_agent_core::types::DynTool> = Vec::new();

        // 1. Built-in tools (read, bash, edit, write, grep, find, ls).
        //    The whole built-in set is registered up front, matching TS
        //    `createAllToolDefinitions`; only read/bash/edit/write are active by
        //    default, and `--tools` / the `defaultTools` setting can activate
        //    grep/find/ls later. Bash tools receive current session metadata as
        //    PI_* env vars, resolved at each command start (match TS #6967). The
        //    agent reference is bound late (after Agent::new) so model/thinking-
        //    level changes are picked up.
        let bash_agent_ref: Arc<std::sync::Mutex<Option<Arc<Agent>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let bash_session_manager = Arc::new(std::sync::Mutex::new(session_manager));
        let bash_session_env_provider: tools::bash::BashSessionEnvProvider = {
            let agent_ref = bash_agent_ref.clone();
            let sm = bash_session_manager.clone();
            Arc::new(move || {
                let agent_ref = agent_ref.clone();
                let sm = sm.clone();
                Box::pin(async move {
                    // Read session metadata in a scoped block so the MutexGuard
                    // is dropped before any await (keeps the future Send).
                    let (session_id, session_file) = {
                        let sm_guard = sm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        (
                            sm_guard.get_session_id().to_string(),
                            sm_guard
                                .get_session_file()
                                .map(|p| p.to_string_lossy().to_string()),
                        )
                    };
                    // Clone the agent Arc and drop the guard before awaiting.
                    let agent = agent_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    match agent {
                        Some(agent) => {
                            let (model, thinking_level) = agent
                                .with_state(|s| (s.model.clone(), s.thinking_level.clone()))
                                .await;
                            tools::bash::BashSessionEnv {
                                session_id: Some(session_id),
                                session_file,
                                provider: Some(model.provider),
                                model: Some(model.id),
                                thinking_level: Some(thinking_level),
                            }
                        }
                        None => tools::bash::BashSessionEnv {
                            session_id: Some(session_id),
                            session_file,
                            provider: None,
                            model: None,
                            thinking_level: None,
                        },
                    }
                })
            })
        };
        // `read` needs the live model for image handling (TS `ctx?.model`):
        // `inputLimits.images.resize` and the non-vision note.
        let read_model_provider: tools::read::ReadModelProvider = {
            let agent_ref = bash_agent_ref.clone();
            Arc::new(move || {
                let agent_ref = agent_ref.clone();
                Box::pin(async move {
                    let agent = agent_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    match agent {
                        Some(agent) => Some(agent.model().await),
                        None => None,
                    }
                })
            })
        };
        tool_list.extend(tools::create_all_tools_with_model_provider(
            &options.cwd,
            Some(&tools_options),
            Some(bash_session_env_provider),
            Some(read_model_provider),
        ));

        // Exposure metadata for extension tools; built-in and SDK custom tools
        // are `direct` unless they say otherwise.
        let mut tool_exposures: std::collections::HashMap<String, pi_extension_api::ToolExposure> =
            std::collections::HashMap::new();
        let mut tool_namespaces: std::collections::HashMap<
            String,
            pi_extension_api::ToolNamespace,
        > = std::collections::HashMap::new();

        // 2. Custom tools from SDK callers (via custom_tools / ToolDefinition + execute)
        if let Some(ref custom_tools) = options.custom_tools {
            use pi_agent_core::pi_ai_types::ToolExecutionMode;
            for def in custom_tools {
                let tool_name = def.name.clone();
                tool_exposures.insert(def.name.clone(), def.exposure);
                if let Some(namespace) = &def.namespace {
                    tool_namespaces.insert(def.name.clone(), namespace.clone());
                }
                let execute: ToolExecuteFn = if let Some(ref tool_exec) = def.execute {
                    let exec = tool_exec.clone();
                    Arc::new(move |id, params, signal, _on_update| {
                        let exec = exec.clone();
                        Box::pin(async move {
                            let output = exec(id.clone(), params, signal).await?;
                            crate::core::tools::tool_definition_wrapper::tool_call_output_to_agent_result(
                                output,
                            )
                        })
                    })
                } else {
                    Arc::new(move |_id, _params, _signal, _callback| {
                        let err: Box<dyn std::error::Error + Send + Sync> = format!(
                            "Tool '{tool_name}' has no execute — call agent.add_tools() to provide one"
                        ).into();
                        Box::pin(async move { Err(err) })
                    })
                };
                tool_list.push(pi_agent_core::types::AgentTool {
                    constrained_sampling: def.constrained_sampling.clone(),
                    name: def.name.clone(),
                    description: def.description.clone(),
                    label: def.label.clone().unwrap_or_default(),
                    prompt_snippet: def.prompt_snippet.clone(),
                    prompt_guidelines: def.prompt_guidelines.clone(),
                    parameters_schema: def.parameters.clone().unwrap_or(
                        serde_json::json!({"type": "object", "properties": {}, "required": []}),
                    ),
                    execution_mode: def.execution_mode.as_deref().and_then(|m| match m {
                        "sequential" => Some(ToolExecutionMode::Sequential),
                        "parallel" => Some(ToolExecutionMode::Parallel),
                        _ => None,
                    }),
                    prepare_arguments: None,
                    execute,
                });
            }
        }

        // 3. Extension tools from ExtensionRegistry (via handle_tool_call dispatch)
        //    Matches TS _refreshToolRegistry wrapping extension tools into AgentTool entries.
        if let Some(ref registry) = options.extension_registry {
            use pi_agent_core::pi_ai_types::ToolExecutionMode;
            use pi_agent_core::types::AgentToolResult;
            let collected = registry.tools().to_vec();
            for rt in collected {
                let def = rt.definition;
                tool_exposures.insert(def.name.clone(), def.exposure);
                if let Some(namespace) = &def.namespace {
                    tool_namespaces.insert(def.name.clone(), namespace.clone());
                }
                // A tool without an object parameter schema would break the
                // provider request; reject it at registration instead
                // (TS #9300). Rust extensions register programmatically, so the
                // tool is dropped and reported rather than failing a load.
                let has_object_schema = def
                    .parameters
                    .as_ref()
                    .is_some_and(serde_json::Value::is_object);
                if !has_object_schema {
                    emit_to_error_listener(
                        &extension_error_listener,
                        if rt.source_info.path.is_empty() {
                            "<extension>"
                        } else {
                            rt.source_info.path.as_str()
                        },
                        "tool_registration",
                        &format!(
                            "Tool \"{}\" must define an object parameter schema.",
                            def.name
                        ),
                    );
                    continue;
                }
                let ext_tool_name = def.name.clone();
                let ext_reg = Arc::clone(registry);
                let ext_ctx_clone = Arc::clone(&shared_ext_ctx);
                let execute: ToolExecuteFn = Arc::new(move |id, params, signal, on_update| {
                    let reg = Arc::clone(&ext_reg);
                    let ctx = Arc::clone(&ext_ctx_clone);
                    let name = ext_tool_name.clone();
                    // 把 agent 侧的 signal / onUpdate 透传给扩展（对齐 TS
                    // `execute(toolCallId, params, signal, onUpdate, ctx)`）：
                    // 此前这里用 `_signal, _on_update` 丢弃，导致扩展工具既
                    // 不能上报中间进度，也无法响应 Ctrl+C。
                    let on_update: pi_extension_api::ToolUpdateFn = match on_update {
                        Some(callback) => {
                            Arc::new(move |output: pi_extension_api::ToolCallOutput| {
                                let content = crate::core::tools::tool_definition_wrapper::content_blocks_from_values(output.content);
                                callback(AgentToolResult {
                                    content,
                                    details: output.details.unwrap_or(serde_json::Value::Null),
                                    usage: None,
                                    terminate: output.terminate,
                                    structured_content: None,
                                });
                            })
                        }
                        None => pi_extension_api::noop_tool_update(),
                    };
                    let invocation = pi_extension_api::ToolInvocation::new(id, signal, on_update);
                    Box::pin(async move {
                        match crate::core::extensions::dispatcher::dispatch_handle_tool_call(
                            &reg, &name, params, &ctx, &invocation,
                        )
                        .await
                        {
                            Some(output) => {
                                crate::core::tools::tool_definition_wrapper::tool_call_output_to_agent_result(
                                    output,
                                )
                            }
                            None => {
                                Err(format!("Tool '{name}' not handled by any extension").into())
                            }
                        }
                    })
                });
                tool_list.push(pi_agent_core::types::AgentTool {
                    constrained_sampling: def.constrained_sampling.clone(),
                    name: def.name,
                    description: def.description,
                    label: def.label.unwrap_or_default(),
                    prompt_snippet: def.prompt_snippet,
                    prompt_guidelines: def.prompt_guidelines,
                    parameters_schema: def.parameters.unwrap_or(
                        serde_json::json!({"type": "object", "properties": {}, "required": []}),
                    ),
                    execution_mode: def.execution_mode.as_deref().and_then(|m| match m {
                        "sequential" => Some(ToolExecutionMode::Sequential),
                        "parallel" => Some(ToolExecutionMode::Parallel),
                        _ => None,
                    }),
                    prepare_arguments: None,
                    execute,
                });
            }
        }
        // Tools live in a name-keyed registry in TS, so a custom/extension tool
        // overrides a built-in with the same name. Keep the last definition at
        // the first occurrence's position (TS Map#set keeps insertion order).
        let mut unique_tools: Vec<pi_agent_core::types::DynTool> =
            Vec::with_capacity(tool_list.len());
        for tool in std::mem::take(&mut tool_list) {
            match unique_tools.iter_mut().find(|t| t.name == tool.name) {
                Some(slot) => *slot = tool,
                None => unique_tools.push(tool),
            }
        }
        let mut tool_list = unique_tools;

        // Filter the registry by allowed/excluded names (TS `_isAllowedTool`).
        // This runs before the registry snapshot, matching `_refreshToolRegistry`:
        // a tool outside the allowlist is not registered at all, so it cannot be
        // re-activated by `set_active_tools_by_name()` either.
        if let Some(ref allowed) = options.allowed_tool_names {
            tool_list.retain(|t| allowed.contains(&t.name));
        }
        if let Some(ref excluded) = options.excluded_tool_names {
            tool_list.retain(|t| !excluded.contains(&t.name));
        }

        // `tool_search` reaches Deferred/Codemode tools that are registered but
        // not active. It is added before the registry snapshot so it can also
        // activate itself and other tools by name.
        let tool_search_agent: Arc<tokio::sync::Mutex<Option<Arc<Agent>>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let searchable_tools: Vec<&pi_agent_core::types::DynTool> = tool_list
            .iter()
            .filter(|tool| {
                matches!(
                    tool_exposures
                        .get(&tool.name)
                        .copied()
                        .unwrap_or(pi_extension_api::ToolExposure::Direct),
                    pi_extension_api::ToolExposure::Deferred
                        | pi_extension_api::ToolExposure::Codemode
                )
            })
            .collect();
        let runtime_tools =
            std::sync::Arc::new(crate::core::runtime_tools::RuntimeToolManager::default());
        if !searchable_tools.is_empty() {
            let documents: Vec<crate::core::tool_search::ToolSearchDocument> = searchable_tools
                .iter()
                .map(|tool| {
                    let namespace = tool_namespaces.get(&tool.name).map(|namespace| {
                        (
                            namespace.name.as_str(),
                            namespace.description.as_deref(),
                            namespace.instructions.as_deref(),
                        )
                    });
                    crate::core::tool_search::create_tool_search_document(
                        &tool.name,
                        &tool.description,
                        Some(&tool.parameters_schema),
                        namespace,
                    )
                })
                .collect();
            let searchable_registry: std::collections::HashMap<
                String,
                Arc<pi_agent_core::types::DynTool>,
            > = searchable_tools
                .iter()
                .map(|tool| {
                    (
                        tool.name.clone(),
                        Arc::new((*tool).clone()) as Arc<pi_agent_core::types::DynTool>,
                    )
                })
                .collect();
            runtime_tools.seed_search(documents, searchable_registry);
            let agent_slot = Arc::clone(&tool_search_agent);
            let runtime_tools_for_search = Arc::clone(&runtime_tools);
            let execute = Arc::new(
                move |_tool_call_id: String,
                      params: serde_json::Value,
                      _signal: Option<tokio::sync::watch::Receiver<bool>>,
                      _on_update: Option<
                    Arc<
                        dyn Fn(pi_agent_core::types::AgentToolResult<serde_json::Value>)
                            + Send
                            + Sync,
                    >,
                >| {
                    let runtime_tools = Arc::clone(&runtime_tools_for_search);
                    let agent_slot = Arc::clone(&agent_slot);
                    let future: ToolSearchFuture = Box::pin(async move {
                        let query = params
                            .get("query")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| "query must be a string".to_string())?
                            .to_string();
                        if query.trim().is_empty() {
                            return Err("query must not be empty".to_string().into());
                        }
                        let limit = params
                            .get("limit")
                            .and_then(serde_json::Value::as_u64)
                            .map(|limit| limit as usize)
                            .unwrap_or(8);
                        if limit == 0 {
                            return Err("limit must be a positive integer".to_string().into());
                        }
                        let agent = agent_slot
                            .lock()
                            .await
                            .clone()
                            .ok_or_else(|| "tool_search is not ready".to_string())?;
                        let active: std::collections::HashSet<String> = agent
                            .with_state(|s| s.tools.iter().map(|tool| tool.name.clone()).collect())
                            .await;
                        let matches = runtime_tools.search(&query, &active, limit);
                        let additions: Vec<Arc<pi_agent_core::types::DynTool>> =
                            matches.iter().map(|(_, tool)| Arc::clone(tool)).collect();
                        let names: Vec<String> =
                            matches.iter().map(|(name, _)| name.clone()).collect();
                        if additions.is_empty() {
                            return Ok(pi_agent_core::types::AgentToolResult {
                                content: vec![pi_agent_core::pi_ai_types::text_block(
                                    "No matching tools found.".to_string(),
                                )],
                                details: serde_json::json!({"loaded": []}),
                                usage: None,
                                terminate: None,
                                structured_content: None,
                            });
                        }
                        agent.add_tools(additions).await;
                        let text = format!(
                            "Loaded {} tool{}. They are available from your next call:\n{}",
                            names.len(),
                            if names.len() == 1 { "" } else { "s" },
                            names
                                .iter()
                                .map(|name| format!("- {name}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        );
                        Ok(pi_agent_core::types::AgentToolResult {
                            content: vec![pi_agent_core::pi_ai_types::text_block(text)],
                            details: serde_json::json!({"loaded": names}),
                            usage: None,
                            terminate: None,
                            structured_content: None,
                        })
                    });
                    future
                },
            );
            tool_list.push(pi_agent_core::types::AgentTool {
                constrained_sampling: None,
                name: "tool_search".to_string(),
                description: "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.".to_string(),
                label: "tool_search".to_string(),
                prompt_snippet: Some(
                    "Search for tools that are not loaded yet and load the matches".to_string(),
                ),
                prompt_guidelines: None,
                parameters_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Search query for deferred tools."},
                        "limit": {"type": "number", "description": "Maximum number of tools to return. Defaults to 8."}
                    },
                    "required": ["query"]
                }),
                execution_mode: None,
                prepare_arguments: None,
                execute,
            });
            runtime_tools.mark_tool_search_present();
            tool_exposures.insert(
                "tool_search".to_string(),
                pi_extension_api::ToolExposure::Direct,
            );
        }

        // Snapshot the full registry (TS `_toolRegistry`): every declarable
        // tool, active or not.
        let tool_registry: Vec<Arc<pi_agent_core::types::DynTool>> = tool_list
            .iter()
            .map(|t| Arc::new(t.clone()) as Arc<pi_agent_core::types::DynTool>)
            .collect();

        // 5. Collect tool prompt metadata from every registered tool.
        //    Matches TS `_toolPromptSnippets` / `_toolPromptGuidelines`, which
        //    are built from the whole definition registry; the prompt "tools"
        //    section then lists only the active subset (step 7).
        //    Built-in tools carry their own prompt_snippet / prompt_guidelines
        //    on the AgentTool (matching TS ToolDefinition.promptSnippet).
        let tool_snippets: std::collections::HashMap<String, String> = {
            let mut map = options.tool_snippets.clone().unwrap_or_default();
            for tool in &tool_list {
                if let Some(ref snippet) = tool.prompt_snippet {
                    // Collapse all whitespace runs to single spaces (matching
                    // TS _normalizePromptSnippet: \r\n → space, \s+ → space).
                    let normalized = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !normalized.is_empty() {
                        map.insert(tool.name.clone(), normalized);
                    }
                }
            }
            if let Some(ref custom_tools) = options.custom_tools {
                for def in custom_tools {
                    if let Some(ref snippet) = def.prompt_snippet {
                        let normalized = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
                        if !normalized.is_empty() {
                            map.insert(def.name.clone(), normalized);
                        }
                    }
                }
            }
            map
        };

        let prompt_guidelines: Vec<String> = {
            let mut guidelines = options.prompt_guidelines.clone().unwrap_or_default();
            for tool in &tool_list {
                if let Some(ref g) = tool.prompt_guidelines {
                    for line in g {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() {
                            guidelines.push(trimmed);
                        }
                    }
                }
            }
            if let Some(ref custom_tools) = options.custom_tools {
                for def in custom_tools {
                    if let Some(ref g) = def.prompt_guidelines {
                        for line in g {
                            let trimmed = line.trim().to_string();
                            if !trimmed.is_empty() {
                                guidelines.push(trimmed);
                            }
                        }
                    }
                }
            }
            guidelines
        };

        // 6. Activate the initial tool set.
        //
        //    Built-in tools are gated by `initial_active_tool_names` (the SDK
        //    fills it from `--tools` or the `defaultTools` setting). Naming a
        //    tool in the allowlist activates it even when it is not active by
        //    default — TS `_refreshToolRegistry`: "Naming a tool activates it
        //    even when it is not active by default." Custom/extension tools are
        //    always active (matching TS `includeAllExtensionTools: true`).
        let initial_active = options
            .initial_active_tool_names
            .clone()
            .unwrap_or_else(|| {
                // TS: no explicit `tools` allowlist → `defaultTools` setting,
                // falling back to `DEFAULT_TOOL_NAMES` (an explicit empty list
                // means "no built-in tools").
                settings_manager.resolved_default_tools()
            });
        let allowed_names: std::collections::HashSet<String> = options
            .allowed_tool_names
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let custom_names: std::collections::HashSet<String> = options
            .custom_tools
            .as_ref()
            .map(|ct| ct.iter().map(|d| d.name.clone()).collect())
            .unwrap_or_default();
        let explicit_activation = |name: &str| {
            initial_active.iter().any(|tool| tool == name) || allowed_names.contains(name)
        };
        tool_list.retain(|t| {
            let exposure = tool_exposures
                .get(&t.name)
                .copied()
                .unwrap_or(pi_extension_api::ToolExposure::Direct);
            let explicit = explicit_activation(&t.name);
            let visible = match exposure {
                pi_extension_api::ToolExposure::Hidden => false,
                pi_extension_api::ToolExposure::Deferred
                | pi_extension_api::ToolExposure::Codemode => explicit,
                pi_extension_api::ToolExposure::Direct
                | pi_extension_api::ToolExposure::ModelOnly => true,
            };
            visible
                && (custom_names.contains(&t.name) || !tools::is_builtin_tool(&t.name) || explicit)
        });
        let active_tool_names: Vec<String> = tool_list.iter().map(|t| t.name.clone()).collect();
        let tools: Vec<Arc<pi_agent_core::types::DynTool>> = tool_list
            .into_iter()
            .map(|t| Arc::new(t) as Arc<pi_agent_core::types::DynTool>)
            .collect();

        // 7. Build the system prompt from the ACTIVE tool set, matching TS
        //    `_rebuildSystemPrompt(activeNames)` (the snippet map above still
        //    covers every registered tool).
        let system_prompt_options = system_prompt::BuildSystemPromptOptions {
            cwd: options.cwd.clone(),
            custom_prompt: options.custom_prompt,
            append_system_prompt: options.append_system_prompt,
            selected_tools: Some(active_tool_names),
            tool_snippets: Some(tool_snippets),
            prompt_guidelines: Some(prompt_guidelines),
            context_files: Some(options.context_files),
            skills: Some(options.skills),
            ..Default::default()
        };
        let system_prompt_message =
            system_prompt::build_system_prompt_message(&system_prompt_options);
        let system_prompt = system_prompt::build_system_prompt(&system_prompt_options);

        let initial_state = AgentState {
            system_prompt: system_prompt.clone(),
            model: options.model.clone(),
            thinking_level: options.thinking_level,
            tools,
            messages: vec![system_prompt_message],
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: Default::default(),
            error_message: None,
        };

        let convert_to_llm = options
            .convert_to_llm
            .unwrap_or_else(|| Arc::new(messages::convert_to_llm));

        let base_stream_fn = options.stream_fn.unwrap_or_else(|| {
            Arc::new(|_model, _ctx, _thinking, _opts| {
                Box::pin(async {
                    Err::<pi_agent_core::pi_ai_types::StreamResponse, _>(
                        "No stream function configured".into(),
                    )
                })
            })
        });
        // Wrap the configured stream function so a session request restarts
        // prompt cache warming (TS sdk.ts `streamFn`). Compaction and summary
        // requests carry their own routing ids and must not replace the entry.
        let stream_fn = {
            let base = Arc::clone(&base_stream_fn);
            let slot = Arc::clone(&cache_warmer_slot);
            let agent_slot = Arc::clone(&bash_agent_ref);
            Arc::new(
                move |model: pi_agent_core::pi_ai_types::Model,
                      context: pi_agent_core::pi_ai_types::Context,
                      thinking: Option<pi_agent_core::pi_ai_types::ThinkingLevel>,
                      request_options: pi_agent_core::types::StreamFnOptions| {
                    let base = Arc::clone(&base);
                    let slot = Arc::clone(&slot);
                    let agent_slot = Arc::clone(&agent_slot);
                    let fut: StreamFnFuture = Box::pin(async move {
                        let warmer = {
                            let guard = slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.clone()
                        };
                        if let Some(slot_value) = warmer {
                            let is_session_request = request_options.session_id.as_deref()
                                == Some(slot_value.session_id.as_str());
                            if is_session_request {
                                let agent = agent_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clone();
                                if let Some(agent) = agent {
                                    let request_messages = agent.messages().await;
                                    let request_model = model.clone();
                                    let is_current = {
                                        let agent = Arc::clone(&agent);
                                        let request_messages = request_messages.clone();
                                        let request_model = request_model.clone();
                                        Arc::new(move || {
                                            // A writer is mid-update: treat the run as
                                            // still current; the next refresh re-checks.
                                            agent
                                                .try_with_state(|current| {
                                                    current.model.provider == request_model.provider
                                                        && current.model.id == request_model.id
                                                        && request_messages.len()
                                                            <= current.messages.len()
                                                        && request_messages
                                                            .iter()
                                                            .zip(current.messages.iter())
                                                            .all(|(a, b)| a == b)
                                                })
                                                .unwrap_or(true)
                                        })
                                    };
                                    let options = {
                                        let transport =
                                            request_options.transport.as_ref().and_then(|t| {
                                                serde_json::from_value::<
                                                    pi_agent_core::pi_ai::types::Transport,
                                                >(
                                                    serde_json::json!(
                                                    t
                                                )
                                                )
                                                .ok()
                                            });
                                        let base_options = crate::core::sdk::build_stream_options(
                                            crate::core::sdk::StreamOptionsInput {
                                                model: &request_model,
                                                context: &context,
                                                thinking: thinking.clone(),
                                                options: request_options.clone(),
                                                transport,
                                            },
                                            request_options.headers.clone(),
                                        );
                                        pi_agent_core::pi_ai_types::SimpleStreamOptions {
                                            base: base_options,
                                            reasoning: thinking.clone(),
                                            thinking_budgets: request_options
                                                .thinking_budgets
                                                .clone(),
                                            deferred: None,
                                            debug: None,
                                        }
                                    };
                                    let request = crate::core::cache_warmer::CacheWarmRequest {
                                        model: request_model.clone(),
                                        context: context.clone(),
                                        options,
                                    };
                                    slot_value.warmer.lock().await.start(request, is_current);
                                }
                            }
                        }
                        base(model, context, thinking, request_options).await
                    });
                    fut
                },
            )
        };

        // Wire extension before/after_tool_call hooks into the agent's tool
        // execution loop. When an extension registry is present, each tool call
        // is dispatched to extension handlers that may block it (before) or
        // transform its result (after).

        let before_tool_call: Option<BeforeToolCallFn> =
            options.extension_registry.as_ref().map(|registry| {
                let before_reg = Arc::clone(registry);
                let before_ctx = Arc::clone(&shared_ext_ctx);
                let before: BeforeToolCallFn = Arc::new(move |ctx, signal| {
                    let reg = Arc::clone(&before_reg);
                    let ctx_ref = Arc::clone(&before_ctx);
                    Box::pin(async move {
                        crate::core::extensions::dispatcher::dispatch_tool_call(
                            crate::core::extensions::dispatcher::DispatchToolCallParams {
                                registry: &reg,
                                ctx: &ctx,
                                ext_ctx: &ctx_ref,
                                signal,
                            },
                        )
                        .await
                    })
                });
                before
            });

        // `after_tool_call` is always installed: besides extension `tool_result`
        // hooks it normalizes image blocks a tool returned with the **current**
        // model's resize profile (TS `agent.afterToolCall` →
        // `normalizeToolResultImages`, which runs after the hook so images an
        // extension injected are normalized too).
        let after_tool_call: Option<AfterToolCallFn> = {
            let registry = options.extension_registry.clone();
            let after_ctx = Arc::clone(&shared_ext_ctx);
            let images_agent_ref = Arc::clone(&bash_agent_ref);
            // `imageAutoResize` has no runtime setter in this port (the settings
            // UI is not ported), so a snapshot is equivalent; TS reads it live.
            let image_auto_resize = settings_manager.get_image_auto_resize();
            let after: AfterToolCallFn = Arc::new(move |ctx, _signal| {
                let reg = registry.clone();
                let ctx_ref = Arc::clone(&after_ctx);
                let agent_ref = Arc::clone(&images_agent_ref);
                Box::pin(async move {
                    // 1. Extension `tool_result` hook (may replace content).
                    let hook_result = match &reg {
                        Some(reg) => {
                            crate::core::extensions::dispatcher::dispatch_tool_result(
                                reg, &ctx, &ctx_ref,
                            )
                            .await
                        }
                        None => None,
                    };
                    let content = hook_result
                        .as_ref()
                        .and_then(|r| r.content.clone())
                        .unwrap_or_else(|| ctx.result.content.clone());
                    let is_error = hook_result
                        .as_ref()
                        .and_then(|r| r.is_error)
                        .unwrap_or(ctx.is_error);

                    // 2. Image normalization against the live model.
                    let auto_resize = image_auto_resize;
                    let model = {
                        let agent = agent_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        match agent {
                            Some(agent) => Some(agent.model().await),
                            None => None,
                        }
                    };
                    let resize = model
                        .as_ref()
                        .and_then(|m| m.input_limits.as_ref())
                        .and_then(|limits| limits.images.as_ref())
                        .and_then(|images| images.resize.clone());
                    let normalized = crate::utils::tool_result_images::normalize_tool_result_images(
                        content.clone(),
                        auto_resize,
                        resize.as_ref(),
                    );

                    if hook_result.is_none() && normalized.is_none() {
                        return None;
                    }
                    Some(pi_agent_core::types::AfterToolCallResult {
                        content: Some(normalized.unwrap_or(content)),
                        details: hook_result.as_ref().and_then(|r| r.details.clone()),
                        is_error: Some(is_error),
                        terminate: hook_result.as_ref().and_then(|r| r.terminate),
                        usage: hook_result.as_ref().and_then(|r| r.usage.clone()),
                        structured_content: None,
                    })
                })
            });
            Some(after)
        };

        // Wire the context event hook: extensions can modify messages before
        // they are sent to the LLM.
        let transform_context: Option<TransformContextFn> =
            options.extension_registry.as_ref().map(|registry| {
                let dispatch_reg = Arc::clone(registry);
                let ctx_clone = Arc::clone(&shared_ext_ctx);
                let error_listener = Arc::clone(&extension_error_listener);
                let closure =
                    move |messages: Vec<AgentMessage>,
                          _signal: Option<tokio::sync::watch::Receiver<bool>>| {
                        let reg = Arc::clone(&dispatch_reg);
                        let ctx_ref = Arc::clone(&ctx_clone);
                        let error_listener = Arc::clone(&error_listener);
                        Box::pin(async move {
                            let serialized: Vec<serde_json::Value> = messages
                                .iter()
                                .map(|m| serde_json::to_value(m).unwrap_or_default())
                                .collect();
                            // `context` handlers see the conversation only and Pi
                            // restores the prompt/tool state; `context_with_system`
                            // then runs on the full transcript and its result is
                            // sent verbatim (TS `emitContext`).
                            let with_system = crate::core::extensions::dispatcher::dispatch_context(
                                &reg,
                                &serialized,
                                &ctx_ref,
                            )
                            .await;
                            let (modified, dropped_leading_system) =
                                crate::core::extensions::dispatcher::dispatch_context_with_system(
                                    &reg,
                                    with_system,
                                    &ctx_ref,
                                )
                                .await;
                            if let Some(handler) = dropped_leading_system {
                                emit_to_error_listener(
                                    &error_listener,
                                    &handler,
                                    "context_with_system",
                                    "Handler removed the leading system message; the request has no prompt or initial tool declarations. Keep it at index 0 or replace a dropped prefix with the current system message.",
                                );
                            }
                            // Deserialize back; an unconvertible list falls back
                            // to the original transcript.
                            let deserialized: Vec<Option<AgentMessage>> = modified
                                .into_iter()
                                .map(|v| serde_json::from_value(v).ok())
                                .collect();
                            match deserialized.into_iter().collect::<Option<Vec<_>>>() {
                                Some(deserialized) => deserialized,
                                None => messages,
                            }
                        })
                            as std::pin::Pin<
                                Box<dyn std::future::Future<Output = Vec<AgentMessage>> + Send>,
                            >
                    };
                Arc::new(closure) as TransformContextFn
            });

        // Wire the before_provider_request event: extensions can inspect/modify
        // the provider request payload before it is sent.
        // Wire the before_provider_request event: extensions can inspect/modify
        // the provider request payload before it is sent.
        let on_payload: Option<PayloadHookFn> =
            options.extension_registry.as_ref().map(|registry| {
                let payload_reg = Arc::clone(registry);
                let ctx_clone = Arc::clone(&shared_ext_ctx);
                let closure = move |payload: serde_json::Value| {
                    let reg = Arc::clone(&payload_reg);
                    let ctx_ref = Arc::clone(&ctx_clone);
                    Box::pin(async move {
                        crate::core::extensions::dispatcher::dispatch_before_provider_request(
                            &reg, payload, &ctx_ref,
                        )
                        .await
                    })
                        as std::pin::Pin<
                            Box<dyn std::future::Future<Output = Option<serde_json::Value>> + Send>,
                        >
                };
                Arc::new(closure) as PayloadHookFn
            });

        // Wire the before_provider_headers event: extensions can modify
        // HTTP request headers before they are sent to the provider.
        let on_headers: Option<HeadersHookFn> =
            options.extension_registry.as_ref().map(|registry| {
                let headers_reg = Arc::clone(registry);
                let ctx_clone = Arc::clone(&shared_ext_ctx);
                let closure = move |headers: std::collections::HashMap<String, String>| {
                    let reg = Arc::clone(&headers_reg);
                    let ctx_ref = Arc::clone(&ctx_clone);
                    Box::pin(async move {
                        crate::core::extensions::dispatcher::dispatch_before_provider_headers(
                            &reg, headers, &ctx_ref,
                        )
                        .await
                    })
                        as std::pin::Pin<
                            Box<
                                dyn std::future::Future<
                                        Output = std::collections::HashMap<String, String>,
                                    > + Send,
                            >,
                        >
                };
                Arc::new(closure) as HeadersHookFn
            });

        // Wire the after_provider_response event: extensions can inspect
        // provider HTTP response status and headers.
        let on_provider_response: Option<ProviderResponseHookFn> =
            options.extension_registry.as_ref().map(|registry| {
                let resp_reg = Arc::clone(registry);
                let ctx_clone = Arc::clone(&shared_ext_ctx);
                let closure =
                    move |status: u16, headers: std::collections::HashMap<String, String>| {
                        let reg = Arc::clone(&resp_reg);
                        let ctx_ref = Arc::clone(&ctx_clone);
                        tokio::spawn(async move {
                            crate::core::extensions::dispatcher::dispatch_after_provider_response(
                                &reg, status, headers, &ctx_ref,
                            )
                            .await;
                        });
                    };
                Arc::new(closure) as ProviderResponseHookFn
            });

        // Wire the API key resolution callback so the agent loop can
        // look up keys from env vars, registered providers, and models.json config.
        let model_registry_for_key = model_registry.clone();
        let get_api_key: Option<pi_agent_core::types::GetApiKeyFn> =
            Some(std::sync::Arc::new(move |provider: String| {
                let registry = model_registry_for_key.clone();
                Box::pin(async move { registry.get_api_key_for_provider(&provider) })
            }));

        // Provider request settings (match TS `sdk.ts` streamFn): timeouts and
        // retries default from settings when the request does not override them.
        let provider_retry = settings_manager.get_provider_retry_settings();
        let http_idle_timeout_ms = settings_manager.get_http_idle_timeout_ms();
        // SDKs treat timeout=0 as immediate; use max int32 to disable.
        let effective_timeout_ms = if http_idle_timeout_ms == 0 {
            2_147_483_647
        } else {
            http_idle_timeout_ms
        };

        let agent_options = pi_agent_core::agent::AgentOptions {
            initial_state: Some(initial_state),
            convert_to_llm: Some(convert_to_llm),
            stream_fn: Some(stream_fn),
            timeout_ms: provider_retry.timeout_ms.or(Some(effective_timeout_ms)),
            websocket_connect_timeout_ms: settings_manager.get_websocket_connect_timeout_ms(),
            max_retries: provider_retry.max_retries,
            max_retry_delay_ms: provider_retry.max_retry_delay_ms,
            session_id: Some(
                bash_session_manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_session_id()
                    .to_string(),
            ),
            before_tool_call,
            after_tool_call,
            transform_context,
            on_payload,
            on_headers,
            on_provider_response,
            get_api_key,
            // Refresh system prompt / tools / model / thinking level before
            // each turn (matching TS _installAgentNextTurnRefresh which sets
            // agent.prepareNextTurnWithContext). The agent reference is bound
            // late via bash_agent_ref (set after Agent::new).
            prepare_next_turn_with_context: {
                let agent_ref = bash_agent_ref.clone();
                Some(Arc::new(move |_turn, _signal| {
                    let agent_ref = agent_ref.clone();
                    Box::pin(async move {
                        let agent = agent_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone()?;
                        Some(
                            agent
                                .with_state(|s| pi_agent_core::types::AgentLoopTurnUpdate {
                                    context: None,
                                    messages: None,
                                    model: Some(s.model.clone()),
                                    thinking_level: Some(s.thinking_level.clone()),
                                    system_prompt: Some(s.system_prompt.clone()),
                                    tools: Some(s.tools.clone()),
                                })
                                .await,
                        )
                    })
                }))
            },
            // SessionManager is canonical for provider requests: every request
            // rebuilds `context.messages` from the (edit-aware) session
            // projection, matching TS `_installAgentRequestProjection`.
            prepare_request: {
                let session_ref = bash_session_manager.clone();
                Some(Arc::new(move |request, _signal| {
                    let session_ref = session_ref.clone();
                    Box::pin(async move {
                        let messages = {
                            let mgr = session_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            mgr.build_projected_context_messages()
                        };
                        Some(pi_agent_core::types::AgentRequestUpdate {
                            context: Some(pi_agent_core::types::AgentContext {
                                system_prompt: request.context.system_prompt.clone(),
                                messages,
                                tools: request.context.tools.clone(),
                            }),
                            ..Default::default()
                        })
                    })
                }))
            },
            // Turn-end boundary (TS `_installAgentBoundaryHooks`): dispatch
            // `turn_end` boundary handlers before `turn_end`, commit their
            // session-entry drafts, and honor `continue`.
            finish_turn: {
                let registry = options.extension_registry.clone();
                let session_ref = bash_session_manager.clone();
                let agent_ref = bash_agent_ref.clone();
                let error_listener = Arc::clone(&extension_error_listener);
                let pending_custom = Arc::clone(&pending_custom_messages);
                match registry {
                    Some(registry) => Some(Arc::new(move |
                        turn: pi_agent_core::types::AgentTurnContext,
                        _signal: Option<tokio::sync::watch::Receiver<bool>>,
                    | {
                        let registry = registry.clone();
                        let session_ref = session_ref.clone();
                        let agent_ref = agent_ref.clone();
                        let error_listener = Arc::clone(&error_listener);
                        let pending_custom = pending_custom.clone();
                        Box::pin(async move {
                            use pi_extension_api::{
                                AgentActivityOutcome, BoundaryContextPreview, BoundaryKind,
                                BoundaryState, SessionBoundaryDraft,
                            };
                            // No participating handler: skip all preview work.
                            if !registry
                                .hook_runner()
                                .has_boundary_handlers(BoundaryKind::TurnEnd)
                            {
                                return None;
                            }
                            let outcome = match &turn.message {
                                pi_agent_core::types::AgentMessage::Assistant {
                                    stop_reason, ..
                                } => match stop_reason {
                                    Some(pi_agent_core::pi_ai_types::StopReason::Aborted) => {
                                        AgentActivityOutcome::Aborted
                                    }
                                    Some(pi_agent_core::pi_ai_types::StopReason::Error) => {
                                        AgentActivityOutcome::Error
                                    }
                                    _ => AgentActivityOutcome::Completed,
                                },
                                _ => AgentActivityOutcome::Completed,
                            };
                            // TS `_getPendingBoundaryMessages`: queued steering /
                            // follow-up messages plus custom messages awaiting a
                            // safe boundary.
                            let mut pending_messages = {
                                let agent = agent_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clone();
                                match agent {
                                    Some(a) => a.peek_queued_messages().await,
                                    None => Vec::new(),
                                }
                            };
                            pending_messages.extend(
                                pending_custom
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .iter()
                                    .cloned(),
                            );
                            let pending_custom_context = !pending_custom
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .is_empty();
                            let pending: Vec<serde_json::Value> = pending_messages
                                .iter()
                                .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null))
                                .collect();
                            let agent = agent_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let has_queued = match agent {
                                Some(a) => a.has_queued_messages().await,
                                None => false,
                            };
                            let build = |drafts: &[SessionBoundaryDraft]| {
                                let sm = session_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                build_boundary_preview(
                                    &sm,
                                    drafts,
                                    pending.clone(),
                                    BoundaryKind::TurnEnd,
                                    has_queued,
                                    pending_custom_context,
                                )
                            };
                            let initial = build(&[]).unwrap_or(BoundaryContextPreview {
                                context_entries: Vec::new(),
                                context_messages: Vec::new(),
                                llm_messages: Vec::new(),
                                pending_messages: Vec::new(),
                                can_continue: false,
                            });
                            let state = BoundaryState {
                                entries: Vec::new(),
                                continue_: false,
                                context: initial,
                                outcome,
                            };
                            let result = registry
                                .hook_runner()
                                .run_boundary(BoundaryKind::TurnEnd, state, build)
                                .await;
                            if result.valid && !result.entries.is_empty() {
                                {
                                    let mut sm = session_ref
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    let _ = apply_boundary_drafts(&mut sm, &result.entries);
                                }
                                let msgs = session_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .build_projected_context_messages();
                                let agent = agent_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clone();
                                if let Some(agent) = agent {
                                    agent.set_initial_messages(msgs).await;
                                }
                            }
                            if result.valid && result.continue_ {
                                // A continuation needs runnable model context:
                                // rebuild the baseline preview (drafts are
                                // already committed) and reject otherwise
                                // (TS `_dispatchTurnEndBoundary`).
                                let can_continue = build(&[]).map(|p| p.can_continue).unwrap_or(false);
                                if !can_continue {
                                    report_invalid_boundary_continuation(
                                        &error_listener,
                                        "turn_end",
                                    );
                                    return None;
                                }
                                Some(pi_agent_core::types::AgentTurnDecision::Continue)
                            } else {
                                None
                            }
                        })
                    })),
                    None => None,
                }
            },
            ..Default::default()
        };

        let agent = Arc::new(Agent::new(agent_options));
        *tool_search_agent.lock().await = Some(Arc::clone(&agent));
        runtime_tools.set_agent(Arc::clone(&agent));
        // Bind the agent reference used by the bash tool's session-env provider
        // (resolved at each command start, match TS #6967).
        *bash_agent_ref
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(agent.clone());
        // 扩展 RuntimeHandle 的模型 / thinking level getter 也读这个 agent。
        *ext_agent_ref
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(agent.clone());
        let session_manager = bash_session_manager;

        let initial_active_tool_names = options.initial_active_tool_names.unwrap_or_else(|| {
            ["read", "bash", "edit", "write"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        });

        let session_cwd = options.cwd.clone();
        let session_cwd_for_ext = session_cwd.clone();
        // Build tool definitions registry (matching TS `_toolDefinitions`).
        let mut tool_definitions: std::collections::HashMap<
            String,
            crate::core::extensions::ToolDefinition,
        > = std::collections::HashMap::new();
        // Base definitions: every registered built-in tool (TS
        // `_baseToolDefinitions`), active or not, exposed through
        // `getAllTools()` / `getToolDefinition()` with a `<builtin:name>`
        // source.
        for tool in &tool_registry {
            if !tools::is_builtin_tool(&tool.name) {
                continue;
            }
            let mut def =
                crate::core::tools::tool_definition_wrapper::create_tool_definition_from_agent_tool(
                    tool.as_ref(),
                );
            def.source_info = Some(crate::core::extensions::create_builtin_source_info(
                &tool.name,
            ));
            tool_definitions.insert(def.name.clone(), def);
        }
        // TS `_isAllowedTool`: definitions outside the allowlist / inside the
        // denylist are not part of the registry at all.
        let is_allowed_tool = |name: &str| -> bool {
            if let Some(ref allowed) = options.allowed_tool_names {
                if !allowed.iter().any(|entry| entry == name) {
                    return false;
                }
            }
            if let Some(ref excluded) = options.excluded_tool_names {
                if excluded.iter().any(|entry| entry == name) {
                    return false;
                }
            }
            true
        };
        if let Some(ref custom_tools) = options.custom_tools {
            for def in custom_tools {
                if !is_allowed_tool(&def.name) {
                    continue;
                }
                let mut def = def.clone();
                // SDK tools carry a synthetic source (matching TS
                // createSyntheticSourceInfo(`<sdk:${name}>`, { source: "sdk" })).
                def.source_info = Some(crate::core::extensions::create_synthetic_source_info(
                    format!("<sdk:{}>", def.name),
                    "sdk".to_string(),
                    None,
                    None,
                    None,
                ));
                tool_definitions.insert(def.name.clone(), def);
            }
        }
        if let Some(ref registry) = options.extension_registry {
            for rt in registry.tools().to_vec() {
                if !is_allowed_tool(&rt.definition.name) {
                    continue;
                }
                let mut def = rt.definition;
                def.source_info = Some(rt.source_info);
                tool_definitions.entry(def.name.clone()).or_insert(def);
            }
        }

        // Clone registry ref for extension provider registration (before it's moved into self)
        let model_registry_for_ext = model_registry.clone();

        // Apply configured compaction settings (`enabled`/`reserveTokens`/
        // `keepRecentTokens`) from the settings manager (TS
        // `getCompactionSettings()`). `keepRecentTokens` drives cut-point selection.
        let compaction_runtime_settings = {
            let reserve = settings_manager.get_compaction_reserve_tokens();
            let enabled = settings_manager.get_compaction_enabled();
            let keep_recent = settings_manager.get_compaction_keep_recent_tokens();
            CompactionSettings {
                reserve_tokens: reserve,
                compact_on_threshold: enabled,
                keep_recent_tokens: keep_recent,
                model_overrides: settings_manager.get_compaction_settings().model_overrides,
            }
        };

        let mut session = Self {
            agent,
            session_manager: session_manager.clone(),
            settings_manager: Arc::new(std::sync::Mutex::new(settings_manager)),
            model_registry,
            compaction_settings: Arc::new(std::sync::Mutex::new(compaction_runtime_settings)),
            cwd: session_cwd.clone(),
            scoped_models: Vec::new(),
            initial_active_tool_names,
            uses_default_tools: options.uses_default_tools,
            allowed_tool_names: options.allowed_tool_names,
            excluded_tool_names: options.excluded_tool_names,
            extension_registry: options.extension_registry,
            ext_ctx: {
                // RuntimeHandle 提供真实 cwd/agent_dir（noop() 返回空串，
                // 扩展 spawn 子进程或写状态文件时会失败/落错位置）。
                let mut ext_runtime_handle = crate::core::extensions::RuntimeHandle::noop();
                let ext_cwd = session_cwd_for_ext.clone();
                ext_runtime_handle.get_cwd = std::sync::Arc::new(move || ext_cwd.clone());
                let ext_agent_dir = session_agent_dir.clone();
                ext_runtime_handle.get_agent_dir =
                    std::sync::Arc::new(move || ext_agent_dir.clone());
                install_ext_agent_state_getters(
                    &mut ext_runtime_handle,
                    &ext_agent_ref,
                    &ext_initial_model,
                    &ext_initial_thinking_level,
                );
                // Extensions can register providers (match TS `registerProvider`, #019e4ad68).
                crate::core::extensions::install_register_provider_hook(
                    &mut ext_runtime_handle,
                    model_registry_for_ext.clone(),
                );
                {
                    let mut ctx = ExtensionContext::new(
                        session_cwd_for_ext.clone(),
                        false,
                        delegating_ui(Arc::clone(&extension_ui_binding)),
                        ext_runtime_handle,
                    );
                    ctx.set_project_trusted(ext_project_trusted);
                    ctx
                }
            },
            // 实时 UI 绑定（工具/钩子闭包共享的上下文也通过它读取）。
            extension_ui_binding,
            tool_registry,
            runtime_tools,
            #[cfg(feature = "mcp")]
            mcp_connections: Arc::new(std::sync::Mutex::new(Vec::new())),
            pre_prompt_wait: std::sync::Mutex::new(None),
            tool_definitions,
            resource_loader: std::sync::Mutex::new(options.resource_loader),
            system_prompt_options: Some({
                // Save the build options without the selected-tool list so
                // set_active_tools_by_name can rebuild the prompt when the
                // active tool set changes (matching TS _rebuildSystemPrompt).
                let mut opts = system_prompt_options.clone();
                opts.selected_tools = None;
                opts
            }),
            base_system_prompt: Arc::new(std::sync::Mutex::new(system_prompt.clone())),
            extension_resource_paths: None,
            session_start_reason: options.session_start_reason.clone(),
            pending_bash_messages: std::sync::Mutex::new(Vec::new()),
            extension_state_view: options.extension_state_view,
            extension_action_rx: options
                .extension_action_rx
                .map(|rx| Arc::new(std::sync::Mutex::new(rx))),
            js_invalidator: None,
            extension_error_listener: Arc::clone(&extension_error_listener),
            event_listeners: Arc::new(std::sync::Mutex::new(SessionListenerRegistry::default())),
            _agent_subscription: Arc::new(std::sync::Mutex::new(None)),
            turn_index: Arc::new(std::sync::Mutex::new(0)),
            is_agent_run_active: Arc::new(std::sync::Mutex::new(false)),
            agent_run_abort_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            is_emitting_agent_settled: Arc::new(std::sync::Mutex::new(false)),
            deferred_settled_actions: Arc::new(std::sync::Mutex::new(Vec::new())),
            idle_notify: Arc::new(Notify::new()),
            steering_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
            follow_up_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_next_turn_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_custom_messages: Arc::clone(&pending_custom_messages),
            cache_warmer: None,
            retry_attempt: Arc::new(std::sync::Mutex::new(0)),
            retry_abort: Arc::new(std::sync::Mutex::new(None)),
            overflow_recovery_attempted: Arc::new(std::sync::Mutex::new(false)),
            last_assistant_message: Arc::new(std::sync::Mutex::new(None)),
            compaction_abort: Arc::new(std::sync::Mutex::new(None)),
            auto_compaction_abort: Arc::new(std::sync::Mutex::new(None)),
            branch_summary_abort: Arc::new(std::sync::Mutex::new(None)),
            bash_abort: Arc::new(std::sync::Mutex::new(None)),
        };

        // Bind extension runtime actions (matching TS _bindExtensionCore):
        // pi.sendMessage() / pi.sendUserMessage() delegate to the session.
        // The closures capture the shared Arc fields and spawn the async work
        // (TS's sendMessage is fire-and-forget too).
        {
            let agent = session.agent.clone();
            let session_manager = session.session_manager.clone();
            let is_agent_run_active = session.is_agent_run_active.clone();
            let pending_next_turn = session.pending_next_turn_messages.clone();
            let send_message = {
                let agent = agent.clone();
                let session_manager = session_manager.clone();
                let is_agent_run_active = is_agent_run_active.clone();
                let pending_next_turn = pending_next_turn.clone();
                let is_emitting_agent_settled = session.is_emitting_agent_settled.clone();
                let deferred_settled_actions = session.deferred_settled_actions.clone();
                let pending_custom_messages = session.pending_custom_messages.clone();
                let event_listeners = session.event_listeners.clone();
                std::sync::Arc::new(move |message: String, options: Option<serde_json::Value>| {
                    let agent = agent.clone();
                    let session_manager = session_manager.clone();
                    let is_agent_run_active = is_agent_run_active.clone();
                    let pending_next_turn = pending_next_turn.clone();
                    let is_emitting_agent_settled = is_emitting_agent_settled.clone();
                    let deferred_settled_actions = deferred_settled_actions.clone();
                    let pending_custom_messages = pending_custom_messages.clone();
                    let event_listeners = event_listeners.clone();
                    tokio::spawn(async move {
                        // The message is a JSON string (extensions serialize
                        // their event); derive customType from its "type" field.
                        let parsed: serde_json::Value =
                            serde_json::from_str(&message).unwrap_or(serde_json::Value::Null);
                        let custom_type = parsed
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("custom")
                            .to_string();
                        let opts = options.unwrap_or(serde_json::Value::Null);
                        // Keep "absent" distinct from `false`: TS tests
                        // `triggerTurn !== false` for the streaming branch and
                        // truthiness for the trigger branch.
                        let trigger_turn = opts.get("triggerTurn").and_then(|v| v.as_bool());
                        let deliver_as = opts
                            .get("deliverAs")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let timestamp = chrono::Utc::now().timestamp_millis();
                        let app_message = AgentMessage::Custom {
                            custom_type: custom_type.clone(),
                            content: pi_agent_core::types::CustomContent::Text(message.clone()),
                            display: true,
                            details: None,
                            timestamp,
                        };
                        if deliver_as.as_deref() == Some("nextTurn") {
                            pending_next_turn
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(app_message);
                            return;
                        }
                        let is_active = *is_agent_run_active
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // Branches follow TS `sendCustomMessage` in order.
                        if is_active && trigger_turn != Some(false) {
                            if deliver_as.as_deref() == Some("followUp") {
                                agent.follow_up(app_message).await;
                            } else {
                                agent.steer(app_message).await;
                            }
                            return;
                        }
                        if trigger_turn == Some(true) {
                            // A turn requested from an `agent_settled` handler
                            // starts after every handler finished; the session
                            // entry is appended then too (TS defers before
                            // appending anything).
                            if *is_emitting_agent_settled
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                            {
                                deferred_settled_actions
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(DeferredSettledAction::CustomTurn {
                                        custom_type: custom_type.clone(),
                                        message: app_message,
                                    });
                                return;
                            }
                            session_manager
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .append_custom_message_entry(
                                    &custom_type,
                                    serde_json::to_value(&app_message).unwrap_or_default(),
                                    true,
                                    None,
                                );
                            agent.process(vec![app_message]).await.ok();
                            return;
                        }
                        if is_active {
                            // Appending now would land between an assistant tool
                            // call and its result; flush at the next boundary.
                            pending_custom_messages
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(app_message);
                            return;
                        }
                        append_custom_message(
                            &session_manager,
                            &event_listeners,
                            &agent,
                            app_message,
                        )
                        .await;
                    });
                })
            };
            let send_user_message = {
                let agent = agent.clone();
                let session_manager = session_manager.clone();
                let is_agent_run_active = is_agent_run_active.clone();
                let pending_next_turn = pending_next_turn.clone();
                std::sync::Arc::new(move |content: String, options: Option<serde_json::Value>| {
                    let agent = agent.clone();
                    let session_manager = session_manager.clone();
                    let is_agent_run_active = is_agent_run_active.clone();
                    let pending_next_turn = pending_next_turn.clone();
                    tokio::spawn(async move {
                        let opts = options.unwrap_or(serde_json::Value::Null);
                        let deliver_as = opts
                            .get("deliverAs")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let timestamp = chrono::Utc::now().timestamp_millis();
                        let message = AgentMessage::User {
                            content: vec![ContentBlock::text(&content)],
                            timestamp,
                        };
                        if deliver_as.as_deref() == Some("nextTurn") {
                            pending_next_turn
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(message);
                            return;
                        }
                        if *is_agent_run_active
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                        {
                            if deliver_as.as_deref() == Some("followUp") {
                                agent.follow_up(message).await;
                            } else {
                                agent.steer(message).await;
                            }
                            return;
                        }
                        session_manager
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .append_message(serde_json::to_value(&message).unwrap_or_default());
                        agent.update_state(|s| s.messages.push(message)).await;
                    });
                })
            };
            session.ext_ctx.runtime.send_message = send_message;
            session.ext_ctx.runtime.send_user_message = send_user_message;
            // 中止当前 run（对齐原版 ctx.abort() → agent.abort()）：取消 active
            // run 的 CancellationToken。扩展 hook 是同步 Fn，不能 await
            // wait_for_idle，这里 spawn 任务只做 cancel（对齐 TS
            // abortCurrentTurn 的 best-effort 语义）。
            let agent_for_abort = session.agent.clone();
            session.ext_ctx.runtime.abort = std::sync::Arc::new(move || {
                let agent = agent_for_abort.clone();
                tokio::spawn(async move {
                    agent.abort().await;
                });
            });
            // 自动延续通道：同步把一条 follow-up 入队（agent 空闲/已 settled
            // 时由 prompt() 尾部的 settled 循环消费并启动新一轮，供扩展在
            // agent_settled 边界自动延续）。
            let agent_for_queue = session.agent.clone();
            // 镜像队列文本（对齐 TS `_queueFollowUp` 推入 `_followUpMessages`）：
            // Esc 中断时 TUI 靠它把排队消息还原回编辑器，且 message_start
            // 消费时会从镜像移除，不会残留。
            let follow_up_mirror = session.follow_up_messages.clone();
            session.ext_ctx.runtime.queue_follow_up =
                std::sync::Arc::new(move |content: String| {
                    let message = AgentMessage::User {
                        content: vec![pi_agent_core::pi_ai_types::text_block(&content)],
                        timestamp: chrono::Utc::now().timestamp_millis(),
                    };
                    // 同步入队（settled 时队列空闲；极端竞争下 try_lock 失败
                    // 则丢弃——下一轮延续会重新评估）。
                    if let Ok(mut q) = agent_for_queue.follow_up_queue_try_lock() {
                        let id = q.enqueue(message);
                        follow_up_mirror
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(PendingQueueItem {
                                id,
                                text: content.clone(),
                            });
                    }
                });
            // 会话 custom entry 通道（对齐原版 sessionManager 的
            // appendCustomEntry / getEntries，供扩展持久化自定义状态，
            // 如扩展自己的状态条目——跨 compaction 保留、重启可恢复）。
            let sm_for_append = session.session_manager.clone();
            session.ext_ctx.runtime.append_custom_entry =
                std::sync::Arc::new(move |custom_type: &str, data: Option<serde_json::Value>| {
                    sm_for_append
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .append_custom_entry(custom_type, data);
                });
            let sm_for_entries = session.session_manager.clone();
            session.ext_ctx.runtime.get_custom_entries = std::sync::Arc::new(move || {
                use crate::core::session_manager::SessionEntry;
                let sm = sm_for_entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                sm.get_entries()
                    .iter()
                    .filter_map(|e| match e {
                        SessionEntry::Custom {
                            custom_type, data, ..
                        } => Some(serde_json::json!({
                            "customType": custom_type,
                            "data": data,
                        })),
                        _ => None,
                    })
                    .collect()
            });
        }

        // ── Dispatch resources_discover event to extensions ──
        // Notifies extensions that resources have been loaded, allowing them
        // to contribute additional resource paths (skillPaths, promptPaths, themePaths).
        // The returned paths are stored for future use (e.g., when reloading resources).
        if let Some(ref registry) = session.extension_registry {
            let ext_ctx = session.ext_ctx.clone();
            let cwd = session.cwd.clone();
            let ext_paths = crate::core::extensions::dispatcher::dispatch_resources_discover(
                registry,
                &cwd,
                // TS `extendResourcesFromExtensions(this._sessionStartEvent.reason
                // === "reload" ? "reload" : "startup")`.
                if session.session_start_reason == "reload" {
                    "reload"
                } else {
                    "startup"
                },
                &ext_ctx,
            )
            .await;
            // Store extension-contributed paths for future resource reloads
            if !ext_paths.skill_paths.is_empty()
                || !ext_paths.prompt_paths.is_empty()
                || !ext_paths.theme_paths.is_empty()
            {
                // Convert ResourcesDiscoverResult (Vec<String>) to ResourceExtensionPaths (Vec<(String, SourceInfo)>)
                use crate::core::source_info::{SourceInfo, SourceOrigin, SourceScope};
                let ext_resource_paths = crate::core::resource_loader::ResourceExtensionPaths {
                    skill_paths: ext_paths
                        .skill_paths
                        .iter()
                        .map(|p| {
                            (
                                p.clone(),
                                SourceInfo {
                                    path: p.clone(),
                                    source: "extension".to_string(),
                                    scope: SourceScope::Project,
                                    origin: SourceOrigin::Package,
                                    base_dir: None,
                                },
                            )
                        })
                        .collect(),
                    prompt_paths: ext_paths
                        .prompt_paths
                        .iter()
                        .map(|p| {
                            (
                                p.clone(),
                                SourceInfo {
                                    path: p.clone(),
                                    source: "extension".to_string(),
                                    scope: SourceScope::Project,
                                    origin: SourceOrigin::Package,
                                    base_dir: None,
                                },
                            )
                        })
                        .collect(),
                    theme_paths: ext_paths
                        .theme_paths
                        .iter()
                        .map(|p| {
                            (
                                p.clone(),
                                SourceInfo {
                                    path: p.clone(),
                                    source: "extension".to_string(),
                                    scope: SourceScope::Project,
                                    origin: SourceOrigin::Package,
                                    base_dir: None,
                                },
                            )
                        })
                        .collect(),
                };
                session.extension_resource_paths = Some(ext_resource_paths);
                // TS `extendResourcesFromExtensions(\"startup\")`: apply the
                // contributed paths **now** and reload, so skills/prompt
                // templates/themes an extension just registered are usable in
                // this session (before, they only appeared after a manual
                // reload).
                session.reload().await;
            }
        }

        // ── Prompt cache warming (TS sdk.ts `CacheWarmer`) ──
        // Built here because it needs the session manager, the registry and the
        // settings all in one place; the request wrapper installed above reaches
        // it through the slot.
        {
            let session_id = session
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_session_id()
                .to_string();
            let decide: crate::core::cache_warmer::DecideFn = {
                let registry = session.extension_registry.clone();
                let ext_ctx = session.ext_ctx.clone();
                Arc::new(
                    move |event: crate::core::cache_warmer::CacheWarmingDecisionEvent| {
                        let registry = registry.clone();
                        let ext_ctx = ext_ctx.clone();
                        Box::pin(async move {
                            let Some(registry) = registry else {
                                return event.action;
                            };
                            let wire = pi_extension_api::CacheWarmingDecisionEvent {
                                kind: event.kind.clone(),
                                warm_cost: event.warm_cost,
                                miss_cost: event.miss_cost,
                                continuation_probability: event.continuation_probability,
                                action: match event.action {
                                    crate::core::cache_warmer::CacheWarmingAction::Warm => {
                                        pi_extension_api::CacheWarmingAction::Warm
                                    }
                                    crate::core::cache_warmer::CacheWarmingAction::Stop => {
                                        pi_extension_api::CacheWarmingAction::Stop
                                    }
                                },
                            };
                            match registry
                                .hook_runner()
                                .fire_cache_warming_decision(&wire, Some(&ext_ctx))
                                .await
                            {
                                Some(pi_extension_api::CacheWarmingAction::Warm) => {
                                    crate::core::cache_warmer::CacheWarmingAction::Warm
                                }
                                Some(pi_extension_api::CacheWarmingAction::Stop) => {
                                    crate::core::cache_warmer::CacheWarmingAction::Stop
                                }
                                None => event.action,
                            }
                        })
                    },
                )
            };
            let get_mode: Arc<
                dyn Fn() -> crate::core::settings_manager::CacheWarmingMode + Send + Sync,
            > = {
                let settings = Arc::clone(&session.settings_manager);
                Arc::new(move || {
                    settings
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_cache_warming_mode()
                })
            };
            let warmer = Arc::new(tokio::sync::Mutex::new(
                crate::core::cache_warmer::CacheWarmer::new(
                    Arc::new(crate::core::cache_warmer::RegistryCacheWarmModels {
                        registry: Arc::new(session.model_registry.clone()),
                    }),
                    Arc::new(crate::core::cache_warmer::ManagerCacheWarmSession {
                        manager: Arc::clone(&session.session_manager),
                    }),
                    get_mode,
                    decide,
                ),
            ));
            warmer.lock().await.attach(&warmer);
            {
                let mut guard = cache_warmer_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = Some(CacheWarmerSlot {
                    warmer: Arc::clone(&warmer),
                    session_id,
                });
            }
            session.cache_warmer = Some(warmer);
        }

        // ── Register internal agent event handler ──
        // Folds persistence, extension dispatch, and session event dispatch
        // into a single subscription, matching TS `_handleAgentEvent`.
        let internal_listener = session._build_internal_listener();
        let _subscription_handle = session.agent.subscribe(internal_listener).await;
        *session
            ._agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(_subscription_handle);

        session
    }

    /// Temporarily disconnect from agent events (matching TS
    /// `_disconnectFromAgent`). Used by `compact` so the abort's agent_end
    /// isn't processed (persisted / emitted).
    async fn _disconnect_from_agent(&self) {
        let handle = self
            ._agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.unsubscribe().await;
        }
    }

    /// Reconnect to agent events after `_disconnect_from_agent` (matching TS
    /// `_reconnectToAgent` which re-subscribes `_handleAgentEvent`).
    async fn _reconnect_to_agent(&self) {
        if self
            ._agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        let listener = self._build_internal_listener();
        let handle = self.agent.subscribe(listener).await;
        *self
            ._agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    /// Build the internal agent event listener (persistence, extension
    /// dispatch, session event dispatch), matching TS `_handleAgentEvent`.
    /// Rebuilt on reconnect after `_disconnect_from_agent` (matching TS
    /// `_reconnectToAgent` which re-subscribes `_handleAgentEvent`).
    fn _build_internal_listener(&self) -> AgentEventListener {
        let inner_sm = self.session_manager.clone();
        let inner_reg = self.extension_registry.clone();
        let inner_cwd = self.cwd.clone();
        let inner_listeners = self.event_listeners.clone();
        let inner_steering = self.steering_messages.clone();
        let inner_follow_up = self.follow_up_messages.clone();
        let inner_last_assistant = self.last_assistant_message.clone();
        let _inner_retry = self.retry_attempt.clone();
        let _inner_overflow = self.overflow_recovery_attempted.clone();
        let _inner_is_active = self.is_agent_run_active.clone();
        let _inner_idle = self.idle_notify.clone();
        let inner_ext_ctx = self.ext_ctx.clone();
        // Weak on purpose: the listener is stored in the agent's own listener
        // registry, so capturing a strong `Arc<Agent>` here creates an
        // `Agent -> listeners -> closure -> Agent` cycle that keeps the whole
        // conversation alive even after the session is dropped without
        // `dispose_inner()`.
        let inner_agent = std::sync::Arc::downgrade(&self.agent);
        let inner_pending_custom = self.pending_custom_messages.clone();
        let inner_settings = self.settings_manager.clone();
        let turn_index = self.turn_index.clone();
        Arc::new(move |event: AgentEvent, _signal| {
            let sm = inner_sm.clone();
            let reg = inner_reg.clone();
            let ext_ctx = inner_ext_ctx.clone();
            let _cwd = inner_cwd.clone();
            let listeners = inner_listeners.clone();
            let steering = inner_steering.clone();
            let follow_up = inner_follow_up.clone();
            let last_assistant = inner_last_assistant.clone();
            let _retry = _inner_retry.clone();
            let _overflow = _inner_overflow.clone();
            let _is_active = _inner_is_active.clone();
            let _idle = _inner_idle.clone();
            let agent = inner_agent.clone();
            let pending_custom = inner_pending_custom.clone();
            let turn_index = turn_index.clone();
            let inner_settings = inner_settings.clone();

            Box::pin(async move {
                let Some(agent) = agent.upgrade() else {
                    return;
                };
                // ── 1. Handle queue updates and state resets ──
                // Reset overflow recovery on any new user message (matching TS)
                if let AgentEvent::MessageStart { ref message } = event {
                    if let AgentMessage::User { .. } = message.as_ref() {
                        *_overflow
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                    }
                    if let AgentMessage::User { ref content, .. } = message.as_ref() {
                        let message_text: String = content
                            .iter()
                            .filter_map(|b| {
                                if let ContentBlock::Text { text, .. } = b {
                                    Some(text.as_str())
                                } else {
                                    None
                                }
                            })
                            .collect::<Vec<&str>>()
                            .join("");
                        if !message_text.is_empty() {
                            // 入队消息被发送：从镜像里移除最前面的同文本项
                            // （对齐 TS 的文本匹配；镜像与队列都是 FIFO，同
                            // 文本项先入先出，所以 id 的对应关系不会错位）。
                            // steering 优先，其次 follow-up。
                            let consumed = {
                                let mut steer = steering
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match steer.iter().position(|m| m.text == message_text) {
                                    Some(idx) => {
                                        steer.remove(idx);
                                        true
                                    }
                                    None => false,
                                }
                            };
                            let consumed = consumed || {
                                let mut follow = follow_up
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match follow.iter().position(|m| m.text == message_text) {
                                    Some(idx) => {
                                        follow.remove(idx);
                                        true
                                    }
                                    None => false,
                                }
                            };
                            if consumed {
                                let evt = {
                                    let steer = steering
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    let follow = follow_up
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    queue_update_event(&steer, &follow)
                                };
                                let batch: Vec<_> = {
                                    let l = listeners
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    l.iter().cloned().collect()
                                };
                                notify_session_listeners(batch, evt);
                            }
                        }
                    }
                }

                // ── 2. Emit to extensions via HookRunner ──
                if let Some(ref registry) = reg {
                    let hr = registry.hook_runner();
                    if hr.has_handlers() {
                        match &event {
                            AgentEvent::AgentStart => {
                                *turn_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                                hr.fire_agent_start(Some(&ext_ctx)).await;
                            }
                            AgentEvent::AgentEnd { messages } => {
                                let msgs: Vec<serde_json::Value> = messages
                                    .iter()
                                    .map(|m| serde_json::to_value(m).unwrap_or_default())
                                    .collect();
                                let ext_ctx_ae = ext_ctx.clone();
                                hr.fire_agent_end(&msgs, Some(&ext_ctx_ae)).await;
                            }
                            AgentEvent::TurnStart => {
                                let ti = *turn_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                hr.fire_turn_start(
                                    ti,
                                    chrono::Utc::now().timestamp_millis(),
                                    Some(&ext_ctx),
                                )
                                .await;
                            }
                            AgentEvent::TurnEnd {
                                message,
                                tool_results,
                            } => {
                                let ti = *turn_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let msg_val = serde_json::to_value(message).unwrap_or_default();
                                let tr_val: Vec<serde_json::Value> = tool_results
                                    .iter()
                                    .map(|tr| serde_json::to_value(tr).unwrap_or_default())
                                    .collect();
                                let ext_ctx_te = ext_ctx.clone();
                                hr.fire_turn_end(
                                    ti,
                                    &msg_val,
                                    &tr_val,
                                    chrono::Utc::now().timestamp_millis(),
                                    Some(&ext_ctx_te),
                                )
                                .await;
                                *turn_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                            }
                            AgentEvent::MessageStart { message } => {
                                let msg_val = serde_json::to_value(message).unwrap_or_default();
                                hr.fire_message_start(&msg_val, Some(&ext_ctx)).await;
                            }
                            AgentEvent::MessageUpdate {
                                message,
                                assistant_message_event,
                            } => {
                                // Per-delta JSON serialization is expensive; skip
                                // entirely when no handler opts into message_update.
                                if hr.has_message_update_handlers() {
                                    let msg_val = serde_json::to_value(message).unwrap_or_default();
                                    let ame_val = serde_json::to_value(assistant_message_event)
                                        .unwrap_or_default();
                                    hr.fire_message_update(&msg_val, &ame_val, Some(&ext_ctx))
                                        .await;
                                }
                            }
                            AgentEvent::MessageEnd { message } => {
                                let msg_val = serde_json::to_value(message).unwrap_or_default();
                                // Fire void hook (notification) to all handlers
                                hr.fire_message_end(&msg_val, Some(&ext_ctx)).await;
                                // Run modifying hook to allow extensions to modify the message
                                if let Some(ref registry) = reg {
                                    if let Some(mut replacement_val) =
                                        crate::core::extensions::dispatcher::dispatch_message_end(
                                            registry, &msg_val, &ext_ctx,
                                        )
                                        .await
                                    {
                                        // Normalize null content to empty array, matching TS behavior:
                                        // extension handlers can return messages with null/missing content;
                                        // normalize so it never enters agent state or session history.
                                        if let Some(role) =
                                            replacement_val.get("role").and_then(|r| r.as_str())
                                        {
                                            let needs_normalize = matches!(
                                                role,
                                                "user" | "assistant" | "toolResult" | "custom"
                                            ) && replacement_val
                                                .get("content")
                                                .map(|c| c.is_null())
                                                .unwrap_or(false);
                                            if needs_normalize {
                                                if let Some(obj) = replacement_val.as_object_mut() {
                                                    obj.insert(
                                                        "content".to_string(),
                                                        serde_json::Value::Array(Vec::new()),
                                                    );
                                                }
                                            }
                                        }
                                        if let Ok(replacement_msg) = serde_json::from_value::<
                                            pi_agent_core::types::AgentMessage,
                                        >(
                                            replacement_val
                                        ) {
                                            agent.replace_last_message(replacement_msg).await;
                                        }
                                    }
                                }
                            }
                            AgentEvent::ToolExecutionStart {
                                tool_call_id,
                                tool_name,
                                args,
                            } => {
                                hr.fire_tool_execution_start(
                                    tool_call_id.as_str(),
                                    tool_name.as_str(),
                                    args,
                                    Some(&ext_ctx),
                                )
                                .await;
                            }
                            AgentEvent::ToolExecutionUpdate {
                                tool_call_id,
                                tool_name,
                                args,
                                partial_result,
                            } => {
                                hr.fire_tool_execution_update(
                                    tool_call_id.as_str(),
                                    tool_name.as_str(),
                                    args,
                                    partial_result,
                                    Some(&ext_ctx),
                                )
                                .await;
                            }

                            AgentEvent::ToolExecutionEnd {
                                tool_call_id,
                                tool_name,
                                result,
                                is_error,
                            } => {
                                hr.fire_tool_execution_end(
                                    tool_call_id.as_str(),
                                    tool_name.as_str(),
                                    result,
                                    *is_error,
                                    Some(&ext_ctx),
                                )
                                .await;
                            }
                        }
                    }
                }
                // ── 3. Emit to session event listeners ──
                let is_turn_end = matches!(event, AgentEvent::TurnEnd { .. });
                let is_message_end = matches!(event, AgentEvent::MessageEnd { .. });
                let session_event = match event {
                    AgentEvent::AgentEnd { messages } => {
                        // Compute will_retry, matching TS _handleAgentEvent
                        // which calls _willRetryAfterAgentEnd(event).
                        let retry_settings = inner_settings
                            .clone()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_retry_settings();
                        let retry_attempt = *_retry
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // TS passes this.model?.contextWindow ?? 0; the
                        // listener cannot await agent state, so usage-based
                        // overflow cases are disabled (error patterns only).
                        let will_retry = will_retry_after_agent_end(
                            &messages,
                            retry_attempt,
                            &retry_settings,
                            0,
                        );
                        AgentSessionEvent::AgentEnd {
                            messages,
                            will_retry,
                        }
                    }
                    AgentEvent::AgentStart => AgentSessionEvent::AgentStart,
                    AgentEvent::TurnStart => AgentSessionEvent::TurnStart,
                    AgentEvent::TurnEnd {
                        message,
                        tool_results,
                    } => AgentSessionEvent::TurnEnd {
                        message,
                        tool_results,
                    },
                    AgentEvent::MessageStart { message } => AgentSessionEvent::MessageStart {
                        message: (*message).clone(),
                    },
                    AgentEvent::MessageUpdate {
                        message,
                        assistant_message_event,
                    } => AgentSessionEvent::MessageUpdate {
                        message: (*message).clone(),
                        assistant_message_event,
                    },
                    AgentEvent::MessageEnd { message } => AgentSessionEvent::MessageEnd { message },
                    AgentEvent::ToolExecutionStart {
                        tool_call_id,
                        tool_name,
                        args,
                    } => AgentSessionEvent::ToolExecutionStart {
                        tool_call_id,
                        tool_name,
                        args,
                    },
                    AgentEvent::ToolExecutionUpdate {
                        tool_call_id,
                        tool_name,
                        args,
                        partial_result,
                    } => AgentSessionEvent::ToolExecutionUpdate {
                        tool_call_id,
                        tool_name,
                        args,
                        partial_result,
                    },
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        is_error,
                    } => AgentSessionEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        is_error,
                    },
                };
                {
                    let batch: Vec<_> = {
                        let l = listeners
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        l.iter().cloned().collect::<Vec<_>>()
                    };
                    notify_session_listeners(batch, session_event);
                }

                // A turn ends after its assistant message and every tool result, so
                // this is the first point a context-only custom message can be inserted
                // without splitting a tool call from its result. Flushing here also
                // picks up messages queued by `turn_end` handlers (TS `_handleAgentEvent`).
                if is_turn_end {
                    flush_pending_custom_messages(&pending_custom, &sm, &listeners, &agent).await;
                }

                // ── 4. Handle session persistence ──
                // NOTE: re-read the last message from agent state (not `event.message`)
                // so an extension's `replace_last_message` is what gets persisted.
                if is_message_end {
                    let persist_msg = agent.with_state(|s| s.messages.last().cloned()).await;
                    if let Some(ref message) = persist_msg {
                        match message {
                            AgentMessage::Custom {
                                custom_type,
                                content,
                                display,
                                details,
                                ..
                            } => {
                                let content_json = serde_json::to_value(content)
                                    .unwrap_or(serde_json::Value::Null);
                                if let Ok(mut mgr) = sm.lock() {
                                    mgr.append_custom_message_entry(
                                        custom_type,
                                        content_json,
                                        *display,
                                        details.clone(),
                                    );
                                }
                            }
                            AgentMessage::System { .. }
                            | AgentMessage::User { .. }
                            | AgentMessage::Assistant { .. }
                            | AgentMessage::ToolResult { .. } => {
                                let msg_value = serde_json::to_value(message)
                                    .unwrap_or(serde_json::Value::Null);
                                if let Ok(mut mgr) = sm.lock() {
                                    mgr.append_message(msg_value);
                                }
                            }
                            _ => {}
                        }

                        // Track assistant message for auto-compaction
                        if let AgentMessage::Assistant { stop_reason, .. } = message {
                            *last_assistant
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(message.clone());
                            // Reset overflow recovery and emit auto_retry_end on successful
                            // assistant response (matching TS _handleAgentEvent)
                            if stop_reason != &Some(pi_agent_core::pi_ai_types::StopReason::Error) {
                                *_overflow
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                                let retry = *_retry
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if retry > 0 {
                                    let evt = AgentSessionEvent::AutoRetryEnd {
                                        success: true,
                                        attempt: retry,
                                        final_error: None,
                                    };
                                    let batch: Vec<_> = {
                                        let l = listeners
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        l.iter().cloned().collect()
                                    };
                                    notify_session_listeners(batch, evt);
                                    *_retry
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                                }
                            }
                        }
                    }
                }
            })
        })
    }

    // =========================================================================
    // Accessors
    // =========================================================================

    pub fn get_agent(&self) -> &Agent {
        self.agent.as_ref()
    }

    /// Clone the underlying agent handle so long-lived tasks (e.g. a TUI
    /// event loop) can call `abort()` without holding the session lock —
    /// `abort()` is `&self`, but the lock is held for the whole run by
    /// `prompt()` (which runs the agent synchronously under the lock), so
    /// routing abort through the session mutex would deadlock-queue behind
    /// the active run.
    pub fn agent_handle(&self) -> Arc<Agent> {
        self.agent.clone()
    }

    /// Get full agent state, matching TS `get state()`.
    pub async fn get_state(&self) -> AgentState {
        self.agent.state().await
    }

    pub async fn get_messages(&self) -> Vec<AgentMessage> {
        self.agent.messages().await
    }

    /// Load messages from the session manager's file entries into
    /// the agent's in-memory state. Called after restoring from a JSONL file.
    pub async fn load_messages_from_session(&self) -> usize {
        let agent_messages = {
            let mgr = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mgr.get_session_file().is_none() {
                return 0;
            }
            // 用会话投影重建模型上下文（对齐 TS `buildSessionContext()`）：
            // 压缩摘要、context_edit 和 context_reset 边界都会体现在这里，
            // 直接扫 Message 条目会把已经出上下文的历史又拉回来。
            mgr.build_session_projection()
                .messages
                .into_iter()
                .filter_map(agent_message_from_projection)
                .collect::<Vec<AgentMessage>>()
        };
        let count = agent_messages.len();
        if count > 0 {
            self.agent.set_initial_messages(agent_messages).await;
        }
        count
    }

    // =========================================================================
    // Crash Recovery（崩溃续跑）
    // =========================================================================

    /// 从持久化的 transcript 推断中断 run 的待办：哪些工具调用没等到结果，
    /// 以及上下文是否停在需要继续请求模型的位置。
    ///
    /// 每个工具轮边界都是耐久的（assistant 消息带工具调用先落盘，每条工具
    /// 结果完成即追加），所以不需要额外检查点条目：跟末尾一比就能知道
    /// run 停在哪里。
    pub async fn pending_run_state(&self) -> PendingRunState {
        self.agent
            .with_state(|state| pending_run_state_from_messages(&state.messages))
            .await
    }

    /// 给悬空的工具调用补一条 `is_error` 工具结果（不重跑工具本身：崩溃时
    /// 无法知道它有没有副作用）。返回被修补的调用列表。
    ///
    /// 每条补上的结果都会落盘并发 `message_start` / `message_end` 事件。
    pub async fn repair_pending_tool_calls(&self) -> Vec<PendingToolCall> {
        let dangling = self.pending_run_state().await.dangling_tool_calls;
        if dangling.is_empty() {
            return dangling;
        }
        for call in &dangling {
            let message = AgentMessage::ToolResult {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: vec![ContentBlock::text(INTERRUPTED_TOOL_RESULT_TEXT)],
                details: serde_json::Value::Object(Default::default()),
                is_error: true,
                usage: None,
                timestamp: chrono::Utc::now().timestamp_millis(),
            };
            self.get_session_manager()
                .append_message(serde_json::to_value(&message).unwrap_or_default());
            self._emit(AgentSessionEvent::MessageStart {
                message: message.clone(),
            });
            self._emit(AgentSessionEvent::MessageEnd { message });
        }
        // 让内存上下文与落盘一致（补上的 error 结果要在里面）。
        self.refresh_context().await;
        dangling
    }

    /// 恢复被崩溃/强杀打断的 run：修补悬空的工具调用，然后接着跑一轮到
    /// settled（返回时 run 已结束）。
    ///
    /// 已完整的会话（停在 assistant 上且无异常）直接返回空报告。
    pub async fn resume_pending(&self) -> Result<ResumeReport, String> {
        if self.is_streaming().await {
            return Err("Cannot resume while a run is active.".to_string());
        }
        if self.is_compacting() {
            return Err("Cannot resume while compaction is in progress.".to_string());
        }
        let state = self.pending_run_state().await;
        if !state.has_pending_work() {
            return Ok(ResumeReport::default());
        }
        let repaired = self.repair_pending_tool_calls().await;
        self.continue_interrupted_run().await?;
        Ok(ResumeReport {
            repaired_tool_calls: repaired,
            continued: true,
        })
    }

    /// 跑一轮 continuation（续跑被打断的 run），带完整的会话层簿记：
    /// run-active 标志、模型/鉴权预检、post-run 处理与 settled 延续。
    async fn continue_interrupted_run(&self) -> Result<(), String> {
        // 与 prompt() 一样先做模型/鉴权预检，错误信息才可读。
        let model = self.agent.model().await;
        if model.id.is_empty() {
            return Err(
                crate::core::auth_guidance::format_no_model_selected_message(
                    &crate::config::get_docs_path().to_string_lossy(),
                ),
            );
        }
        match self.model_registry.get_api_key_and_headers(&model).await {
            Ok(r) if !r.ok => {
                return Err(if self.model_registry.is_using_oauth(&model) {
                    format!(
                        "Authentication failed for \"{}\". Credentials may have expired or network is unavailable. Run '/login {}' to re-authenticate.",
                        model.provider, model.provider
                    )
                } else {
                    crate::core::auth_guidance::format_no_api_key_found_message(
                        &model.provider,
                        &crate::config::get_docs_path().to_string_lossy(),
                    )
                });
            }
            Err(e) => return Err(format!("Auth check failed: {e}")),
            _ => {}
        }
        *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.agent_run_abort_requested
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let result = self.agent.continue_run().await.map_err(|e| e.to_string());
        // 与 prompt() 尾部一致：post-run（retry/压缩）→ flush → settled 延续。
        loop {
            if !self._handle_post_agent_run().await {
                break;
            }
        }
        self._flush_pending_bash_messages().await;
        self._flush_pending_custom_messages().await;
        self.run_settled_continuations().await;
        result.map(|_| ())
    }

    pub async fn get_system_prompt(&self) -> String {
        self.agent.system_prompt().await
    }

    pub async fn get_model(&self) -> Model {
        self.agent.model().await
    }

    pub async fn get_thinking_level(&self) -> ThinkingLevel {
        self.agent.thinking_level().await
    }

    pub fn get_cwd(&self) -> &str {
        &self.cwd
    }

    pub fn get_extension_registry(&self) -> Option<Arc<ExtensionRegistry>> {
        self.extension_registry.clone()
    }

    /// Runtime tool registry for tools that appear after session start.
    pub fn runtime_tools(&self) -> Arc<crate::core::runtime_tools::RuntimeToolManager> {
        Arc::clone(&self.runtime_tools)
    }

    /// Install a one-shot wait that runs before the first prompt.
    pub fn set_pre_prompt_wait(&self, wait: PrePromptWait) {
        *self
            .pre_prompt_wait
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(wait);
    }

    /// Replace the MCP connections exposed to the `/mcp` manager.
    #[cfg(feature = "mcp")]
    pub fn set_mcp_connections(
        &self,
        connections: Vec<crate::core::mcp_runtime::McpServerConnection>,
    ) {
        *self
            .mcp_connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = connections;
    }

    /// MCP connections owned by this session.
    #[cfg(feature = "mcp")]
    pub fn mcp_connections(&self) -> Vec<crate::core::mcp_runtime::McpServerConnection> {
        self.mcp_connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The extension UI/context object passed to extension command handlers.
    pub fn get_extension_context(&self) -> &ExtensionContext {
        &self.ext_ctx
    }

    /// Swap in a live UI context (e.g. the TUI's dialog/notify bridge) after
    /// session construction. Headless modes leave the no-op default; the
    /// interactive mode wires real dialogs/notifications this way.
    pub fn set_extension_ui_context(&mut self, ui: crate::core::extensions::ExtensionUIContext) {
        // 换绑实时 UI：所有扩展上下文（含工具调用/钩子闭包在构造期捕获的
        // 共享上下文）的 ui 都是 delegating_ui，调用时从这里实时读取。
        *self
            .extension_ui_binding
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ui;
        // 绑定了真实 UI → `ctx.hasUI = true`（对齐 TS
        // `hasUI() = uiContext !== noOpUIContext`）。
        self.ext_ctx.set_has_ui(true);
    }

    /// 设置扩展运行模式（`"tui"` / `"cli"` / `"headless"`，对齐 TS
    /// `ctx.mode`）。interactive 模式启动时置为 `"tui"`，扩展据此决定
    /// 是否展示 TUI 菜单。
    pub fn set_extension_mode(&mut self, mode: &str) {
        self.ext_ctx.set_mode(mode.to_string());
    }

    pub fn get_session_id(&self) -> String {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_id()
            .to_string()
    }

    pub fn get_session_file(&self) -> Option<std::path::PathBuf> {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_file()
            .map(|p| p.to_path_buf())
    }

    pub fn get_session_dir(&self) -> std::path::PathBuf {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_dir()
            .to_path_buf()
    }

    pub fn get_session_name(&self) -> Option<String> {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_name()
    }

    pub fn set_session_name(&self, name: &str) {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_session_info(name);
        // Emit session_info_changed to session listeners (matching TS
        // setSessionName which calls this._emit).
        self._emit(AgentSessionEvent::SessionInfoChanged {
            name: Some(name.to_string()),
        });
        // Dispatch session_info_changed to extensions
        if let Some(ref registry) = self.extension_registry {
            let reg = Arc::clone(registry);
            let name = name.to_string();
            // ExtensionContext is not Clone, so create a no-op context for fire-and-forget
            let ext_ctx = crate::core::extensions::ExtensionContext::new(
                String::new(),
                false,
                crate::core::extensions::ExtensionUIContext::noop(),
                crate::core::extensions::RuntimeHandle::noop(),
            );
            tokio::spawn(async move {
                crate::core::extensions::dispatcher::dispatch_session_info_changed(
                    &reg,
                    Some(&name),
                    &ext_ctx,
                )
                .await;
            });
        }
    }

    /// Whether the session is currently processing an agent run or post-run
    /// continuation (retry / compaction / queued), matching TS `get isStreaming()`
    /// which returns `_isAgentRunActive`.
    pub async fn is_streaming(&self) -> bool {
        *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the session has no active agent run, retry, auto-compaction, or
    /// queued continuation, matching TS `get isIdle()`.
    pub async fn is_idle(&self) -> bool {
        !*self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn get_error_message(&self) -> Option<String> {
        self.agent.error_message().await
    }

    /// Get context usage information, matching TS getContextUsage().
    /// Returns None if no model is set or context window is unknown.
    pub async fn get_context_usage(&self) -> Option<ContextUsage> {
        let context_window = self.agent.model().await.context_window;
        if context_window == 0 {
            return None;
        }

        // After compaction, the last assistant usage reflects pre-compaction context size.
        // We can only trust usage from an assistant that responded after the latest compaction.
        // If no such assistant exists, context token count is unknown until the next LLM response.
        let branch_entries = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_branch(None);

        // Find the latest context boundary (compaction or context reset)
        let latest_compaction_idx = branch_entries.iter().rposition(|e| {
            matches!(
                e,
                SessionEntry::Compaction { .. } | SessionEntry::ContextReset { .. }
            )
        });

        if let Some(compaction_idx) = latest_compaction_idx {
            // Check if there's a valid assistant usage after the compaction boundary
            let mut has_post_compaction_usage = false;
            for i in (compaction_idx + 1..branch_entries.len()).rev() {
                if let SessionEntry::Message { message, .. } = &branch_entries[i] {
                    if message.get("role").and_then(|r| r.as_str()) == Some("assistant") {
                        let stop_reason = message.get("stopReason").and_then(|r| r.as_str());
                        // Skip aborted and error messages
                        if stop_reason != Some("aborted") && stop_reason != Some("error") {
                            if let Some(usage) = message.get("usage") {
                                // TS `calculateContextTokens`: use `totalTokens`
                                // when present, else sum the components.
                                let total_tokens = usage
                                    .get("totalTokens")
                                    .and_then(|t| t.as_u64())
                                    .unwrap_or(0);
                                let sum_tokens = usage
                                    .get("input")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0)
                                    + usage.get("output").and_then(|v| v.as_u64()).unwrap_or(0)
                                    + usage.get("cacheRead").and_then(|v| v.as_u64()).unwrap_or(0)
                                    + usage
                                        .get("cacheWrite")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0);
                                let context_tokens = if total_tokens > 0 {
                                    total_tokens
                                } else {
                                    sum_tokens
                                };
                                if context_tokens > 0 {
                                    has_post_compaction_usage = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            if !has_post_compaction_usage {
                return None;
            }
        }

        // TS `estimateContextTokens`: use the last valid assistant usage as
        // the base and estimate only the trailing messages after it.
        let (total_tokens, messages_count) = self
            .agent
            .with_state(|s| {
                (
                    crate::core::compaction::estimate_context_tokens(&s.messages).tokens,
                    s.messages.len(),
                )
            })
            .await;

        Some(ContextUsage {
            total_tokens,
            context_window,
            input_tokens: total_tokens,
            output_tokens: 0,
            cache_read_tokens: None,
            cache_write_tokens: None,
            messages_count,
        })
    }

    /// Check whether compaction should be triggered, matching TS shouldCompact().
    pub async fn should_compact(&self) -> bool {
        self.check_auto_compact().await
    }

    /// Get text content of the last assistant message, matching TS.
    pub async fn get_last_assistant_text(&self) -> Option<String> {
        let messages = self.agent.messages().await;
        for msg in messages.iter().rev() {
            if let AgentMessage::Assistant {
                content,
                stop_reason,
                ..
            } = msg
            {
                // Skip aborted messages with no content (matching TS behavior)
                if stop_reason == &Some(pi_agent_core::pi_ai_types::StopReason::Aborted)
                    && content.is_empty()
                {
                    continue;
                }
                let text: String = content
                    .iter()
                    .filter_map(|block| {
                        if let ContentBlock::Text { text, .. } = block {
                            Some(text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<&str>>()
                    .join("")
                    .trim()
                    .to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    pub fn get_scoped_models(&self) -> &[(Model, Option<ThinkingLevel>)] {
        &self.scoped_models
    }

    pub fn set_scoped_models(&mut self, models: Vec<(Model, Option<ThinkingLevel>)>) {
        self.scoped_models = models;
    }

    pub fn get_session_manager(&self) -> std::sync::MutexGuard<'_, SessionManager> {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Shared handle to the current session manager.
    ///
    /// `/new`, `/resume`, and `/fork` swap the `SessionManager` in place
    /// behind this same `Arc`, so a clone observes whichever session is
    /// current when it is read. This lets callers (e.g. the interactive
    /// resume hint) read session state without holding the outer session
    /// mutex, which may be held for the duration of an agent run.
    pub fn session_manager_handle(&self) -> Arc<std::sync::Mutex<SessionManager>> {
        self.session_manager.clone()
    }

    pub fn get_model_registry(&self) -> &ModelRegistry {
        &self.model_registry
    }

    pub fn get_compaction_settings(&self) -> CompactionSettings {
        self.compaction_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_compaction_settings(&self, settings: CompactionSettings) {
        *self
            .compaction_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    pub fn get_initial_active_tool_names(&self) -> &[String] {
        &self.initial_active_tool_names
    }

    pub fn get_allowed_tool_names(&self) -> Option<&[String]> {
        self.allowed_tool_names.as_deref()
    }

    pub fn get_excluded_tool_names(&self) -> Option<&[String]> {
        self.excluded_tool_names.as_deref()
    }

    /// Get pending steering messages (read-only), matching TS getSteeringMessages().
    /// Check if any extension has registered handlers for the given event type,
    /// matching TS `hasExtensionHandlers(eventType)`.
    pub fn has_extension_handlers(&self, _event_type: &str) -> bool {
        self.extension_registry
            .as_ref()
            .map(|r| r.has_handlers())
            .unwrap_or(false)
    }

    /// Get the extension registry (equivalent to TS `get extensionRunner()`).
    /// Panics if no extension registry is configured.
    pub fn extension_runner(&self) -> &Arc<ExtensionRegistry> {
        self.extension_registry
            .as_ref()
            .unwrap_or_else(|| panic!("ExtensionRegistry not configured"))
    }

    /// Bind extensions to the session, matching TS bindExtensions().
    /// In the current Rust architecture, extensions are registered at construction
    /// time via ExtensionRegistry, so this is a no-op for the binding logic.
    /// The bindings are stored for reference and the session_start event is emitted.
    pub async fn bind_extensions(&self, bindings: ExtensionBindings) {
        // Store the error listener (matching TS `_extensionErrorListener`).
        if bindings.on_error.is_some() {
            *self
                .extension_error_listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = bindings.on_error;
        }
        // In TS, this sets _extensionUIContext, _extensionMode, etc. and calls
        // _applyExtensionBindings() + emits session_start to extensions.
        // In Rust, the equivalent is done at construction time via ExtensionContext.
        // Emit session_start to extensions if any are registered.
        self.emit_session_start("startup").await;
    }

    /// Set the extension error listener directly (matching TS
    /// `ExtensionRunner.onError`). `bind_extensions` also wires it via
    /// `ExtensionBindings.on_error`; interactive mode uses this setter
    /// without the rest of the bind flow.
    pub fn set_extension_error_listener(&self, listener: Option<ErrorListener>) {
        *self
            .extension_error_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }

    /// Report an extension error to the bound error listener (matching TS
    /// `ExtensionRunner.emitError`). No-op when no listener is bound.
    pub fn emit_extension_error(&self, extension_path: &str, event: &str, error: &str) {
        emit_to_error_listener(&self.extension_error_listener, extension_path, event, error);
    }

    /// Emit `session_start` to extensions with the given reason, matching TS
    /// `bindExtensions()` which emits the session start event. Used by RPC
    /// mode's rebind after `new_session` (reason "new") / `switch_session`
    /// (reason "resume"), mirroring TS `rebindSession()`.
    pub async fn emit_session_start(&self, reason: &str) {
        if let Some(ref registry) = self.extension_registry {
            crate::core::extensions::dispatcher::dispatch_session_start(
                registry,
                reason,
                &self.ext_ctx,
                None,
            )
            .await;
        }
    }

    /// Create a replaced session context, matching TS createReplacedSessionContext().
    /// Returns a ReplacedSessionContext with send_message and send_user_message methods
    /// bound to this session.
    pub fn create_replaced_session_context(&self) -> ReplacedSessionContext {
        // Bind sendMessage/sendUserMessage to this session (matching TS
        // createReplacedSessionContext which binds sendCustomMessage and
        // sendUserMessage). The closures capture the shared Arc fields and
        // spawn the async work (TS's sendMessage is fire-and-forget too).
        let agent = self.agent.clone();
        let session_manager = self.session_manager.clone();
        let is_agent_run_active = self.is_agent_run_active.clone();
        let pending_next_turn = self.pending_next_turn_messages.clone();
        // Each closure needs its own Arc clones (they are moved into the
        // closures independently).
        let (agent2, sm2, active2, next2) = (
            agent.clone(),
            session_manager.clone(),
            is_agent_run_active.clone(),
            pending_next_turn.clone(),
        );
        ReplacedSessionContext {
            send_message: Some(Box::new(move |message, options| {
                let agent = agent.clone();
                let session_manager = session_manager.clone();
                let is_agent_run_active = is_agent_run_active.clone();
                let pending_next_turn = pending_next_turn.clone();
                tokio::spawn(async move {
                    let opts = options.unwrap_or_default();
                    let timestamp = chrono::Utc::now().timestamp_millis();
                    let app_message = AgentMessage::Custom {
                        custom_type: message.custom_type.clone(),
                        content: pi_agent_core::types::CustomContent::Blocks(
                            message.content.clone(),
                        ),
                        display: message.display.unwrap_or(true),
                        details: message.details.clone(),
                        timestamp,
                    };
                    // deliverAs="nextTurn" → queue for next prompt()
                    if opts.deliver_as.as_deref() == Some("nextTurn") {
                        pending_next_turn
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(app_message);
                        return;
                    }
                    // If streaming, use steer/followUp
                    if *is_agent_run_active
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                    {
                        if opts.deliver_as.as_deref() == Some("followUp") {
                            agent.follow_up(app_message).await;
                        } else {
                            agent.steer(app_message).await;
                        }
                        return;
                    }
                    // Not streaming: persist and optionally trigger a turn
                    session_manager
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .append_custom_message_entry(
                            &message.custom_type,
                            serde_json::to_value(&app_message).unwrap_or_default(),
                            message.display.unwrap_or(true),
                            message.details.clone(),
                        );
                    if opts.trigger_turn {
                        agent.process(vec![app_message]).await.ok();
                    } else {
                        agent.update_state(|s| s.messages.push(app_message)).await;
                    }
                });
            })),
            send_user_message: Some(Box::new(move |content, options| {
                let agent = agent2.clone();
                let session_manager = sm2.clone();
                let is_agent_run_active = active2.clone();
                let pending_next_turn = next2.clone();
                tokio::spawn(async move {
                    let opts = options.unwrap_or_default();
                    let timestamp = chrono::Utc::now().timestamp_millis();
                    let message = AgentMessage::User {
                        content: vec![ContentBlock::text(&content)],
                        timestamp,
                    };
                    if opts.deliver_as.as_deref() == Some("nextTurn") {
                        pending_next_turn
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(message);
                        return;
                    }
                    if *is_agent_run_active
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                    {
                        if opts.deliver_as.as_deref() == Some("followUp") {
                            agent.follow_up(message).await;
                        } else {
                            agent.steer(message).await;
                        }
                        return;
                    }
                    session_manager
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .append_message(serde_json::to_value(&message).unwrap_or_default());
                    agent.update_state(|s| s.messages.push(message)).await;
                });
            })),
        }
    }

    /// Get file-based prompt templates, matching TS `get promptTemplates()`.
    pub fn prompt_templates(&self) -> Vec<crate::core::prompt_templates::PromptTemplate> {
        self.resource_loader()
            .map(|r| r.prompt_templates)
            .unwrap_or_default()
    }

    pub fn get_steering_messages(&self) -> Vec<String> {
        self.get_steering_items()
            .into_iter()
            .map(|item| item.text)
            .collect()
    }

    /// Get pending follow-up messages (read-only), matching TS getFollowUpMessages().
    pub fn get_follow_up_messages(&self) -> Vec<String> {
        self.get_follow_up_items()
            .into_iter()
            .map(|item| item.text)
            .collect()
    }

    /// 待发送 steering 项（稳定 id + 文本），供 UI 渲染可撤回的 chips。
    pub fn get_steering_items(&self) -> Vec<PendingQueueItem> {
        self.steering_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 待发送 follow-up 项（稳定 id + 文本）。
    pub fn get_follow_up_items(&self) -> Vec<PendingQueueItem> {
        self.follow_up_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Current steering mode, matching TS `get steeringMode()`.
    pub async fn steering_mode(&self) -> QueueMode {
        self.agent.steering_mode().await
    }

    /// Current follow-up mode, matching TS `get followUpMode()`.
    pub async fn follow_up_mode(&self) -> QueueMode {
        self.agent.follow_up_mode().await
    }

    /// Whether compaction or branch summarization is currently running,
    /// matching TS `get isCompacting()`.
    pub fn is_compacting(&self) -> bool {
        self.compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
            || self
                .auto_compaction_abort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            || self
                .branch_summary_abort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
    }

    /// Number of pending messages (steering + follow-up), matching TS `get pendingMessageCount()`.
    pub fn pending_message_count(&self) -> usize {
        self.steering_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
            + self
                .follow_up_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
    }

    /// Current retry attempt (0 if not retrying), matching TS `get retryAttempt()`.
    /// Whether a retry is currently in progress, matching TS `get isRetrying()`.
    pub fn is_retrying(&self) -> bool {
        self.retry_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Whether auto-retry is enabled, matching TS `get autoRetryEnabled()`
    /// which reads settingsManager.getRetryEnabled().
    pub fn auto_retry_enabled(&self) -> bool {
        self.settings_manager
            .lock()
            .map(|sm| sm.get_retry_enabled())
            .unwrap_or(true)
    }

    /// Enable or disable auto-retry, matching TS `setAutoRetryEnabled()`
    /// which writes settingsManager.setRetryEnabled.
    pub fn set_auto_retry_enabled(&self, enabled: bool) {
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_retry_enabled(enabled);
        }
    }

    /// Run a synchronous read/write against the session's settings manager.
    ///
    /// Used by the interactive selectors to read current settings and persist
    /// toggles without exposing the internal mutex.
    pub fn with_settings<R>(
        &self,
        f: impl FnOnce(&mut crate::core::settings_manager::SettingsManager) -> R,
    ) -> Option<R> {
        let mut settings = self.settings_manager.lock().ok()?;
        Some(f(&mut settings))
    }

    /// Whether skills are registered as `/skill:<name>` commands, matching
    /// TS `settingsManager.getEnableSkillCommands()` (default true).
    pub fn get_enable_skill_commands(&self) -> bool {
        self.settings_manager
            .lock()
            .map(|sm| sm.get_enable_skill_commands())
            .unwrap_or(true)
    }

    /// Current theme setting (TS `settingsManager.getThemeSetting()`).
    /// `None` when unset — the interactive mode then auto-detects the
    /// terminal background and persists the high-confidence result.
    pub fn get_theme_setting(&self) -> Option<String> {
        self.settings_manager
            .lock()
            .ok()
            .and_then(|sm| sm.get_theme_setting().map(str::to_string))
    }

    /// Persist a theme name (TS `settingsManager.setTheme()`), written to
    /// the global settings scope.
    pub fn set_theme_setting(&self, theme: &str) {
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_theme(theme);
        }
    }

    /// TS `settingsManager.getAutocompleteMaxVisible()`：补全弹窗最大可见行数
    ///（默认 5，clamp 3..=20 在 settings 层完成）。
    pub fn get_autocomplete_max_visible(&self) -> u32 {
        self.settings_manager
            .lock()
            .map(|sm| sm.get_autocomplete_max_visible())
            .unwrap_or(5)
    }

    /// TS `settingsManager.getFullscreenCopyOnSelect()` (default true): the
    /// interactive TUI copies the app-owned selection on mouse release when
    /// enabled.
    pub fn get_fullscreen_copy_on_select(&self) -> bool {
        self.settings_manager
            .lock()
            .map(|sm| sm.get_fullscreen_copy_on_select())
            .unwrap_or(true)
    }

    /// TS `settingsManager.setFullscreenCopyOnSelect()`.
    pub fn set_fullscreen_copy_on_select(&self, enabled: bool) {
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_fullscreen_copy_on_select(enabled);
        }
    }

    pub fn retry_attempt(&self) -> u32 {
        *self
            .retry_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Shared retry-attempt counter for live event bridges. Reading it when a
    /// terminal assistant event arrives lets the TUI use TS's
    /// `Aborted after N retry attempt(s)` wording.
    pub(crate) fn retry_attempt_handle(&self) -> Arc<std::sync::Mutex<u32>> {
        self.retry_attempt.clone()
    }

    /// Insert or remove a named system prompt section and rebuild the prompt.
    ///
    /// Used by built-in integrations (MCP) that need to describe themselves in
    /// the system prompt without changing the session config shape.
    pub async fn set_system_prompt_section(&self, name: &str, content: Option<String>) {
        let Some(mut opts) = self.system_prompt_options.clone() else {
            return;
        };
        let sections = opts.sections.get_or_insert_with(Default::default);
        match content {
            Some(content) => {
                sections.insert(name.to_string(), content);
            }
            None => {
                sections.shift_remove(name);
            }
        }
        let rebuilt = system_prompt::build_system_prompt(&opts);
        *self
            .base_system_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = rebuilt.clone();
        self.agent.set_system_prompt(rebuilt).await;
    }

    /// Get the names of currently active tools, matching TS `getActiveToolNames()`.
    pub async fn get_active_tool_names(&self) -> Vec<String> {
        self.agent
            .state()
            .await
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect()
    }

    /// Get a tool definition by name, matching TS `getToolDefinition()`.
    pub fn get_tool_definition(
        &self,
        name: &str,
    ) -> Option<crate::core::extensions::ToolDefinition> {
        self.tool_definitions
            .get(name)
            .cloned()
            .or_else(|| self.runtime_tools.definition(name))
    }

    /// 扩展工具的自定义渲染回调（TS `renderCall` / `renderResult`），按工具名
    /// 索引。TUI 启动/切换会话时用它注册渲染器。
    pub fn tool_render_fns(
        &self,
    ) -> std::collections::HashMap<String, pi_extension_api::ToolRenderFn> {
        let mut renderers: std::collections::HashMap<String, pi_extension_api::ToolRenderFn> = self
            .tool_definitions
            .iter()
            .filter_map(|(name, def)| def.render.clone().map(|render| (name.clone(), render)))
            .collect();
        for def in self.runtime_tools.definitions() {
            if let Some(render) = def.render {
                renderers.insert(def.name, render);
            }
        }
        renderers
    }

    /// Get all configured tools with name, description, parameter schema,
    /// prompt guidelines, and source metadata, matching TS `getAllTools()`.
    pub fn get_all_tools(&self) -> Vec<crate::core::extensions::ToolInfo> {
        let mut tools: Vec<crate::core::extensions::ToolInfo> = self
            .tool_definitions
            .values()
            .map(|def| crate::core::extensions::ToolInfo {
                name: def.name.clone(),
                description: def.description.clone(),
                parameters: def.parameters.clone(),
                prompt_guidelines: def.prompt_guidelines.clone(),
                exposure: def.exposure,
                namespace: def.namespace.clone(),
                output_schema: def.output_schema.clone(),
                source_info: def.source_info.clone(),
            })
            .collect();
        tools.extend(self.runtime_tools.definitions().into_iter().map(|def| {
            crate::core::extensions::ToolInfo {
                name: def.name.clone(),
                description: def.description.clone(),
                parameters: def.parameters.clone(),
                prompt_guidelines: def.prompt_guidelines.clone(),
                exposure: def.exposure,
                namespace: def.namespace.clone(),
                output_schema: def.output_schema.clone(),
                source_info: def.source_info.clone(),
            }
        }));
        tools
    }

    /// Set active tools by name, matching TS `setActiveToolsByName()`.
    ///
    /// Looks up each name in the full tool registry (which holds every
    /// registered built-in tool, not just the default-active four), so
    /// `set_active_tools_by_name(&["read", "grep", "find", "ls"])` works the
    /// same way as `--tools read,grep,find,ls`. Names that are unknown, were
    /// filtered out by the allowlist/denylist, or are inactive by default are
    /// resolved against the registry; names that are not registered are
    /// silently ignored. The active tools are immediately reflected on
    /// `agent.state.tools` and in the system prompt.
    pub async fn set_active_tools_by_name(&self, tool_names: &[String]) {
        let selected: Vec<Arc<pi_agent_core::types::DynTool>> = tool_names
            .iter()
            .filter_map(|name| {
                self.tool_registry
                    .iter()
                    .find(|t| t.name == *name)
                    .cloned()
                    .or_else(|| self.runtime_tools.tool(name))
            })
            .collect();
        // Write through the shared state — `state()` returns a clone.
        self.agent
            .update_state(|s| s.tools = selected.clone())
            .await;

        // Rebuild the base system prompt with the new tool set (matching TS
        // setActiveToolsByName which calls _rebuildSystemPrompt). Only names
        // that resolved to a registered tool are declared.
        if let Some(mut opts) = self.system_prompt_options.clone() {
            opts.selected_tools = Some(selected.iter().map(|t| t.name.clone()).collect());
            let rebuilt = system_prompt::build_system_prompt(&opts);
            *self
                .base_system_prompt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = rebuilt.clone();
            self.agent.set_system_prompt(rebuilt).await;
        }
    }

    // =========================================================================
    // Extension action bus (JS extension actions)
    // =========================================================================

    /// Build the list of discoverable slash commands, matching TS
    /// `getCommands()`. Order: extension commands, prompt templates, skills.
    pub fn get_commands_info(&self) -> Vec<crate::core::slash_commands::SlashCommandInfo> {
        let mut commands: Vec<crate::core::slash_commands::SlashCommandInfo> = Vec::new();

        // Extension commands → source = "extension" (with `:N` dedup).
        if let Some(registry) = self.get_extension_registry() {
            let resolved =
                crate::core::slash_commands::resolve_extension_commands(registry.commands());
            for cmd in resolved {
                commands.push(crate::core::slash_commands::SlashCommandInfo {
                    name: cmd.invocation_name,
                    description: cmd.description,
                    source: crate::core::slash_commands::SlashCommandSource::Extension,
                    source_info: cmd.source_info,
                });
            }
        }

        // Prompt templates → source = "prompt".
        for template in self.prompt_templates() {
            commands.push(crate::core::slash_commands::SlashCommandInfo {
                name: template.name,
                description: Some(template.description),
                source: crate::core::slash_commands::SlashCommandSource::Prompt,
                source_info: template.source_info,
            });
        }

        // Skills → name = "skill:<name>", source = "skill".
        if let Some(resources) = self.resource_loader() {
            for skill in &resources.skills {
                commands.push(crate::core::slash_commands::SlashCommandInfo {
                    name: format!("skill:{}", skill.name),
                    description: Some(skill.description.clone()),
                    source: crate::core::slash_commands::SlashCommandSource::Skill,
                    source_info: skill.source_info.clone(),
                });
            }
        }
        commands
    }

    /// Refresh the shared extension state snapshot from the current session
    /// state. Called at drain points (turn boundaries) so JS extension
    /// read-actions (`getActiveTools`, `getAllTools`, `getSessionName`, …)
    /// see up-to-date values.
    pub async fn refresh_extension_state(&self) {
        let Some(view) = self.extension_state_view.as_ref() else {
            return;
        };
        // Collect all values before taking the lock so no await happens while
        // the MutexGuard is held.
        let model = self.get_model().await;
        let all_tools = self
            .get_all_tools()
            .into_iter()
            .filter_map(|t| serde_json::to_value(t).ok())
            .collect();
        let commands = self
            .get_commands_info()
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();
        let session_name = self.get_session_name();
        let active_tools = self.get_active_tool_names().await;
        let thinking_level = self.get_thinking_level().await;
        let mut guard = view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.session_name = session_name;
        guard.active_tools = active_tools;
        guard.all_tools = all_tools;
        guard.thinking_level = thinking_level;
        guard.commands = commands;
        guard.model_id = Some(format!("{}/{}", model.provider, model.id));
    }

    /// Register a synchronous callback that invalidates the JS extension
    /// runtime when the session changes (new/fork/switch/reload). The SDK
    /// wires this to the extension runtime.
    pub fn set_js_invalidator(&mut self, invalidator: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.js_invalidator = invalidator;
    }

    /// Apply all queued JS extension write-actions, then refresh the state
    /// snapshot. Called at turn boundaries (start of `prompt`/`steer`/
    /// `follow_up`/`send_user_message`).
    ///
    /// Boxed because `send_user_message` → `prompt` → `drain` is a recursive
    /// async cycle (runtime-safe: the queue is fully drained before any action
    /// is applied, so a nested drain is a no-op).
    pub async fn drain_extension_actions(&self) {
        use crate::core::extensions::action_bus::ExtensionAction;
        Box::pin(async move {
            let Some(rx) = self.extension_action_rx.as_ref() else {
                return;
            };
            let mut actions = Vec::new();
            {
                let mut guard = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while let Ok(action) = guard.try_recv() {
                    actions.push(action);
                }
            }
            for action in actions {
                match action {
                    ExtensionAction::SendMessage {
                        custom_type,
                        content,
                        options_json,
                    } => {
                        let opts = options_json
                            .as_deref()
                            .and_then(|o| serde_json::from_str(o).ok());
                        self.send_custom_message(&custom_type, &content, opts).await;
                    }
                    ExtensionAction::SendUserMessage {
                        content,
                        options_json,
                    } => {
                        let opts = options_json
                            .as_deref()
                            .and_then(|o| serde_json::from_str(o).ok());
                        if let Err(e) = self.send_user_message(&content, opts).await {
                            // Matches TS sendUserMessage().catch((err) =>
                            // runner.emitError(...)) — 走扩展错误监听器
                            // （interactive 模式绑定后以系统消息展示），不
                            // 直接写 stderr。
                            self.emit_extension_error(
                                "<runtime>",
                                "send_user_message",
                                &e.to_string(),
                            );
                        }
                    }
                    ExtensionAction::AppendEntry {
                        custom_type,
                        data_json,
                    } => {
                        let data = data_json
                            .as_deref()
                            .and_then(|d| serde_json::from_str(d).ok());
                        self.session_manager
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .append_custom_entry(&custom_type, data);
                    }
                    ExtensionAction::SetSessionName(name) => {
                        self.set_session_name(&name);
                    }
                    ExtensionAction::SetLabel { entry_id, label } => {
                        // `set_label` panics on unknown entries; guard first.
                        let mut mgr = self
                            .session_manager
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if mgr.get_entry(&entry_id).is_some() {
                            mgr.set_label(&entry_id, label.as_deref());
                        }
                    }
                    ExtensionAction::SetActiveTools(tools) => {
                        self.set_active_tools_by_name(&tools).await;
                    }
                    ExtensionAction::SetThinkingLevel(level) => {
                        self.set_thinking_level(&level, false).await;
                    }
                    ExtensionAction::SetModel(model_id) => {
                        // "provider/model" string, resolved via the model registry.
                        if let Some((provider, id)) = model_id.split_once('/') {
                            if let Some(model) = self.model_registry.find(provider, id) {
                                let _ = self.set_model(model, false).await;
                            }
                        }
                    }
                }
            }
            self.refresh_extension_state().await;
        })
        .await
    }

    // =========================================================================
    // Session Statistics
    // =========================================================================

    /// Get session statistics, matching the original getSessionStats().
    pub fn get_session_stats(&self) -> SessionStats {
        let mgr = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = mgr.get_entries();
        let (
            user_messages,
            assistant_messages,
            tool_calls,
            tool_results,
            total_messages,
            tokens,
            cost,
        ) = compute_session_stats(entries);

        SessionStats {
            session_file: mgr
                .get_session_file()
                .map(|p| p.to_string_lossy().to_string()),
            session_id: mgr.get_session_id().to_string(),
            user_messages,
            assistant_messages,
            tool_calls,
            tool_results,
            total_messages,
            tokens,
            cost,
            ..Default::default()
        }
    }

    // =========================================================================
    // Message Handling
    // =========================================================================

    /// Send a user message to the agent, matching the original prompt() method.
    ///
    /// Refreshes session state from disk before processing the next turn,
    /// ensuring the latest config changes (e.g. tool refresh, session metadata)
    /// are reflected. This aligns with the original TS commit e547bb9.
    ///
    /// After the agent finishes, runs the post-agent-run loop (retry + compaction),
    /// matching TS _runAgentPrompt() + _handlePostAgentRun().
    ///
    /// Returns `Err` when the run cannot start: no model selected or no API key
    /// configured for the model's provider. This mirrors TS prompt() which throws
    /// `formatNoModelSelectedMessage()` / `formatNoApiKeyFoundMessage()` — callers
    /// (RPC/ACP modes) must surface the error to the client instead of reporting a
    /// generic "run failed" failure.
    pub async fn prompt(&self, text: &str, options: Option<PromptOptions>) -> Result<(), String> {
        // A run requested from an `agent_settled` handler starts after every
        // handler finished (TS `prompt()` deferral).
        if *self
            .is_emitting_agent_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            self.deferred_settled_actions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(DeferredSettledAction::Prompt {
                    text: text.to_string(),
                    options,
                });
            return Ok(());
        }
        // Wait once for MCP direct tools that are still connecting (ACP).
        let wait = self
            .pre_prompt_wait
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(wait) = wait {
            wait().await;
        }
        // Apply queued JS extension actions before the turn starts.
        self.drain_extension_actions().await;

        let opts = options.unwrap_or_default();
        let expand_templates = opts.expand_prompt_templates.unwrap_or(true);
        let source = opts.source.as_deref().unwrap_or("interactive");

        // Handle extension commands first (execute immediately, even during streaming),
        // matching TS prompt() which calls _tryExecuteExtensionCommand(text).
        if expand_templates
            && text.starts_with("/")
            && self._try_execute_extension_command(text).await
        {
            if let Some(cb) = &opts.preflight_result {
                cb(true);
            }
            // 扩展命令可能同步入队 follow-up（自动延续）；
            // 与原版 idle 循环一致，这里消费队列启动 run 而不是直接返回。
            self.run_settled_continuations().await;
            return Ok(());
        }

        // TS prompt(): a prompt submitted while a MANUAL compaction is in
        // progress throws — the interactive TUI queues submissions at its own
        // level (compactionQueuedMessages) instead of calling prompt(); RPC /
        // programmatic callers surface this error to the client.
        if self
            .compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err(
                "Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry."
                    .to_string(),
            );
        }

        // Emit input event for extension interception (before skill/template expansion),
        // matching TS prompt() which emits input event before expansion.
        let (current_text, current_images) = if let Some(ref registry) = self.extension_registry {
            match crate::core::extensions::dispatcher::dispatch_input(
                crate::core::extensions::dispatcher::DispatchInputParams {
                    registry,
                    text,
                    source,
                    images: opts.images.as_deref(),
                    streaming_behavior: opts.streaming_behavior.as_deref(),
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await
            {
                crate::core::extensions::dispatcher::InputEventResult::Handled => {
                    if let Some(cb) = &opts.preflight_result {
                        cb(true);
                    }
                    return Ok(());
                }
                crate::core::extensions::dispatcher::InputEventResult::Continue {
                    text: t,
                    images,
                } => (t, images),
            }
        } else {
            (text.to_string(), opts.images.clone())
        };

        // Expand skill commands (/skill:name args) and prompt templates (/template args),
        // matching TS _expandSkillCommand() and expandPromptTemplate().
        let expanded_text = if expand_templates {
            let mut t = current_text;
            t = self._expand_skill_command(&t);
            t = crate::core::prompt_templates::expand_prompt_template(&t, &self.prompt_templates());
            t
        } else {
            current_text
        };

        // Streaming: queue via `_queue_steer`/`_queue_follow_up` (pre-expanded
        // text), matching TS prompt()'s isStreaming branch.
        if self.is_streaming().await {
            let behavior = opts.streaming_behavior.as_deref().unwrap_or("steer");
            if behavior == "follow_up" || behavior == "followUp" {
                self._queue_follow_up(&expanded_text, current_images).await;
            } else {
                self._queue_steer(&expanded_text, current_images).await;
            }
            if let Some(cb) = &opts.preflight_result {
                cb(true);
            }
            return Ok(());
        }

        // Flush any pending bash and custom messages before the new prompt,
        // matching TS prompt()'s _flushPendingBashMessages()/_flushPendingCustomMessages().
        self._flush_pending_bash_messages().await;
        self._flush_pending_custom_messages().await;

        // Validate model and auth before sending,
        // matching TS prompt() which checks model and auth.
        let model = self.agent.model().await;
        if model.id.is_empty() {
            if let Some(cb) = &opts.preflight_result {
                cb(false);
            }
            return Err(
                crate::core::auth_guidance::format_no_model_selected_message(
                    &crate::config::get_docs_path().to_string_lossy(),
                ),
            );
        }
        let auth_result = self.model_registry.get_api_key_and_headers(&model).await;
        match auth_result {
            Ok(r) if !r.ok => {
                if let Some(cb) = &opts.preflight_result {
                    cb(false);
                }
                // OAuth providers get a re-auth hint (matching TS prompt()
                // which checks isUsingOAuth before the generic no-key error).
                if self.model_registry.is_using_oauth(&model) {
                    return Err(format!(
                        "Authentication failed for \"{}\". Credentials may have expired or network is unavailable. Run '/login {}' to re-authenticate.",
                        model.provider, model.provider
                    ));
                }
                return Err(crate::core::auth_guidance::format_no_api_key_found_message(
                    &model.provider,
                    &crate::config::get_docs_path().to_string_lossy(),
                ));
            }
            Err(e) => {
                if let Some(cb) = &opts.preflight_result {
                    cb(false);
                }
                return Err(format!("Auth check failed: {e}"));
            }
            _ => {}
        }
        // Check if we need to compact before sending (catches aborted responses),
        // matching TS prompt() which calls _checkCompaction(lastAssistant, false)
        // with the last assistant message (searched from the end, not just the
        // final message which may be a tool result).
        let msgs = self.agent.messages().await;
        if let Some(last_assistant) = msgs
            .iter()
            .rev()
            .find(|m| matches!(m, AgentMessage::Assistant { .. }))
        {
            self._check_compaction(last_assistant, false).await;
        }

        // Send the prompt with pending next-turn messages injected as context,
        // matching TS prompt() which injects _pendingNextTurnMessages.
        // Preflight passed — the prompt is accepted (matching TS
        // `preflightResult?.(true)` right before `_runAgentPrompt`).
        if let Some(cb) = &opts.preflight_result {
            cb(true);
        }
        self.add_user_text_with_options(&expanded_text, current_images, source)
            .await?;

        // Post-agent-run loop: retry + compaction + queued messages
        // Matches TS _runAgentPrompt() which calls _handlePostAgentRun() in a loop.
        loop {
            if !self._handle_post_agent_run().await {
                break;
            }
        }
        // Flush any bash and custom messages queued while the agent was
        // streaming (matching TS _runAgentPrompt's finally block).
        self._flush_pending_bash_messages().await;
        self._flush_pending_custom_messages().await;
        // 自动延续：扩展在 agent_settled 边界可能同步排入
        // follow-up。循环消费直到扩展不再入队（matching TS 交互模式 idle
        // 循环消费 followUp 队列）。
        self.run_settled_continuations().await;
        Ok(())
    }

    /// settled 边界的自动延续循环：agent_settled → 检查 agent follow-up
    /// 队列 → 有则 continue_run（续跑），续跑失败（如首次启动上下文为空）
    /// 则把队列消息作为新 turn 启动；post-run 处理后再 settled，直到队列空。
    ///
    /// 公开给 TUI 交互路径：`prompt()` 尾部与扩展命令执行后调用
    ///（对齐 TS 交互模式 idle 循环消费 followUp 队列），否则扩展在
    /// agent_settled 入队的 owned prompt 永远不会启动。
    pub async fn run_settled_continuations(&self) {
        loop {
            // `agent_before_settle` boundary (TS `_runBeforeSettleBoundary`):
            // an extension may ask for one more provider request.
            let before_settle_continue = self.dispatch_before_settle_boundary().await;
            // `_emit_agent_settled` clears `is_agent_run_active` and notifies
            // idle waiters, so it must run even for an aborted run.
            self._emit_agent_settled().await;
            // An aborted run must not restart through the follow-up queue
            // (v0.87.1 `_agentRunAbortRequested`).
            if self
                .agent_run_abort_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
            if before_settle_continue
                && !self
                    .agent_run_abort_requested
                    .load(std::sync::atomic::Ordering::SeqCst)
                && self.agent.continue_run().await.is_ok()
            {
                loop {
                    if !self._handle_post_agent_run().await {
                        break;
                    }
                }
                self._flush_pending_bash_messages().await;
                continue;
            }
            if !self.agent.has_queued_messages().await {
                break;
            }
            if self
                .agent_run_abort_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
            let continued = self.agent.continue_run().await.is_ok();
            if !continued {
                let queued = self.agent.drain_follow_up_queue().await;
                if queued.is_empty() {
                    break;
                }
                self.agent.process(queued).await.ok();
            }
            loop {
                if !self._handle_post_agent_run().await {
                    break;
                }
            }
            self._flush_pending_bash_messages().await;
        }
    }

    /// Handle post-agent-run tasks: retry, compaction, queued messages.
    /// Returns true if the caller should continue the agent (retry or compaction triggered).
    /// Matches TS _handlePostAgentRun().
    async fn _handle_post_agent_run(&self) -> bool {
        if self
            .agent_run_abort_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        let msg = self
            .last_assistant_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let msg = match msg {
            Some(m) => m,
            None => return false,
        };

        // Check retry
        if self._is_retryable_error(&msg).await && self._prepare_retry(&msg).await {
            // Continue the agent
            self.agent.continue_run().await.ok();
            return true;
        }

        // Emit auto_retry_end if retry attempt was active but not retryable
        if let AgentMessage::Assistant {
            stop_reason,
            error_message,
            ..
        } = &msg
        {
            if stop_reason == &Some(pi_agent_core::pi_ai_types::StopReason::Error) {
                let retry = *self
                    .retry_attempt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if retry > 0 {
                    self._emit(AgentSessionEvent::AutoRetryEnd {
                        success: false,
                        attempt: retry,
                        final_error: error_message.clone(),
                    });
                    *self
                        .retry_attempt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                }
            }
        }

        // Check compaction
        if self._check_compaction(&msg, true).await {
            return true;
        }

        // Check queued messages
        self.agent.has_queued_messages().await
    }

    /// Try to execute an extension command, matching TS _tryExecuteExtensionCommand().
    /// Returns true if the text was handled as an extension command.
    async fn _try_execute_extension_command(&self, text: &str) -> bool {
        if !text.starts_with("/") {
            return false;
        }
        let space_idx = text.find(' ');
        let command_name = if let Some(idx) = space_idx {
            &text[1..idx]
        } else {
            &text[1..]
        };
        let args = if let Some(idx) = space_idx {
            &text[idx + 1..]
        } else {
            ""
        };

        // Look up the command in the extension registry
        if let Some(ref registry) = self.extension_registry {
            let commands = registry.commands();
            if let Some(cmd) = commands.iter().find(|c| c.name == command_name) {
                let ext_ctx = self.ext_ctx.clone();
                (cmd.execute)(args.to_string(), Some(&ext_ctx)).await;
                return true;
            }
        }
        false
    }

    /// Expand skill commands (/skill:name args) to their full content, matching TS _expandSkillCommand().
    /// Returns the expanded text, or the original text if not a skill command or skill not found.
    fn _expand_skill_command(&self, text: &str) -> String {
        if !text.starts_with("/skill:") {
            return text.to_string();
        }

        let space_idx = text.find(' ');
        let skill_name = if let Some(idx) = space_idx {
            &text[7..idx]
        } else {
            &text[7..]
        };
        let args = if let Some(idx) = space_idx {
            text[idx + 1..].trim()
        } else {
            ""
        };

        // Look up the skill in the resource loader
        let skills = self.resource_loader().map(|r| r.skills).unwrap_or_default();
        if let Some(skill) = skills.iter().find(|s| s.name == skill_name) {
            match std::fs::read_to_string(&skill.file_path) {
                Ok(content) => {
                    let body = crate::utils::frontmatter::strip_frontmatter(&content)
                        .trim()
                        .to_string();
                    let skill_block = format!(
                        r#"<skill name="{}" location="{}">
References are relative to {}.

{}
</skill>"#,
                        skill.name, skill.file_path, skill.base_dir, body
                    );
                    if args.is_empty() {
                        skill_block
                    } else {
                        format!(
                            "{}

{}",
                            skill_block, args
                        )
                    }
                }
                Err(e) => {
                    // Emit the error like extension commands do (matching TS
                    // _expandSkillCommand which calls emitError).
                    self.emit_extension_error(&skill.file_path, "skill_expansion", &e.to_string());
                    text.to_string()
                }
            }
        } else {
            text.to_string()
        }
    }

    /// Flush pending bash messages into agent state, matching TS _flushPendingBashMessages().
    async fn _flush_pending_bash_messages(&self) {
        let messages: Vec<serde_json::Value> = std::mem::take(
            &mut *self
                .pending_bash_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if messages.is_empty() {
            return;
        }
        for msg_value in &messages {
            // Persist to the canonical session and refresh the finalized context
            // once after all queued bash messages are appended (TS
            // `_flushPendingBashMessages`).
            self.get_session_manager().append_message(msg_value.clone());
        }
        self.refresh_context().await;
    }

    /// Send a prompt with options and inject pending next-turn messages as context,
    /// matching TS prompt() which injects _pendingNextTurnMessages alongside the user message.
    async fn add_user_text_with_options(
        &self,
        text: &str,
        images: Option<Vec<ContentBlock>>,
        _source: &str,
    ) -> Result<(), String> {
        *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        // A new run clears the previous abort request (v0.87.1 resets
        // `_agentRunAbortRequested` at run start).
        self.agent_run_abort_requested
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // Dispatch before_agent_start to extensions before the agent loop starts.
        // Extensions can cancel the agent start, modify the system prompt, or
        // inject custom messages (matching TS emitBeforeAgentStart).
        let mut extension_messages: Option<Vec<AgentMessage>> = None;
        if let Some(ref registry) = self.extension_registry {
            let (state_messages, state_system_prompt) = self
                .agent
                .with_state(|s| (s.messages.clone(), s.system_prompt.clone()))
                .await;
            let images_ref = images.as_deref();
            // Dispatch against the base system prompt (matching TS which
            // passes this._baseSystemPrompt) so extension modifications don't
            // accumulate across turns.
            let base_prompt = self
                .base_system_prompt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let result = crate::core::extensions::dispatcher::dispatch_before_agent_start(
                crate::core::extensions::dispatcher::DispatchBeforeAgentStartParams {
                    registry,
                    system_prompt: &base_prompt,
                    messages: &state_messages,
                    images: images_ref,
                    system_prompt_options: None,
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await;
            if result.cancelled {
                *self
                    .is_agent_run_active
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                return Ok(());
            }
            // Apply the modified system prompt from extensions
            if result.system_prompt != state_system_prompt {
                self.agent.set_system_prompt(result.system_prompt).await;
            }
            extension_messages = result.messages;
        }

        let timestamp = chrono::Utc::now().timestamp_millis();
        let mut content = vec![ContentBlock::text(text)];
        if let Some(images) = images {
            content.extend(images);
        }

        // Build messages array: user message + extension custom messages +
        // pending next-turn messages as context (matching TS prompt() which
        // injects before_agent_start messages and _pendingNextTurnMessages).
        let mut messages = vec![AgentMessage::User { content, timestamp }];
        if let Some(ext_msgs) = extension_messages {
            messages.extend(ext_msgs);
        }

        // Inject any pending "nextTurn" messages as context alongside the user message,
        // matching TS prompt() which injects _pendingNextTurnMessages.
        let pending = std::mem::take(
            &mut *self
                .pending_next_turn_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        messages.extend(pending);

        // User message is persisted by the event subscriber on MessageEnd
        if let Ok(mut mgr) = self.session_manager.lock() {
            mgr.set_run_prompt(text);
        }
        // Propagate agent-loop start failures (e.g. agent already busy) instead
        // of swallowing them: TS _runAgentPrompt() lets `agent.prompt()` throw,
        // and the ACP/RPC layer must surface the real error rather than report
        // a generic "run failed" (no AgentEnd) failure.
        self.agent
            .process(messages)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Check if an assistant message has a retryable error.
    /// Context overflow is NOT retryable (handled by compaction instead).
    /// Matches TS _isRetryableError().
    async fn _is_retryable_error(&self, message: &AgentMessage) -> bool {
        let context_window = self.agent.model().await.context_window;
        is_retryable_error(message, context_window)
    }

    /// Prepare a retry with exponential backoff.
    /// Returns true if the caller should continue the agent.
    /// Matches TS _prepareRetry().
    async fn _prepare_retry(&self, message: &AgentMessage) -> bool {
        // Read retry settings from settings manager, matching TS
        // settingsManager.getRetrySettings() (enabled + backoff).
        let retry_settings = self
            .settings_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_retry_settings();
        if !retry_settings.enabled.unwrap_or(true) {
            return false;
        }
        let max_retries = retry_settings.max_retries.unwrap_or(3);
        let base_delay_ms = retry_settings.base_delay_ms.unwrap_or(2000);

        let (retry_count, delay_ms) = {
            let mut retry = self
                .retry_attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *retry += 1;

            if *retry > max_retries {
                *retry -= 1;
                return false;
            }

            (*retry, base_delay_ms * 2u64.pow(*retry - 1))
        };
        let error_message = if let AgentMessage::Assistant { error_message, .. } = message {
            error_message
                .clone()
                .unwrap_or_else(|| "Unknown error".to_string())
        } else {
            "Unknown error".to_string()
        };

        self._emit(AgentSessionEvent::AutoRetryStart {
            attempt: retry_count,
            max_attempts: max_retries,
            delay_ms,
            error_message: error_message.clone(),
        });

        // Remove error message from agent state (keep in session for history),
        // matching TS _prepareRetry().
        let msgs = self.agent.messages().await;
        if msgs.last().map(|m| m.role()) == Some("assistant") {
            let mut truncated = msgs;
            truncated.pop();
            self.agent.set_initial_messages(truncated).await;
        }

        // Create abort controller for retry backoff, matching TS `this._retryAbortController = new AbortController()`
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        *self
            .retry_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);

        // Wait for backoff with abort support, matching TS await with AbortController
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {
                // Backoff completed normally
                *self.retry_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            _ = rx.changed() => {
                // Retry was aborted — emit the end event so the UI can clean
                // up (matching TS _prepareRetry's catch branch).
                *self.retry_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                let attempt = *self.retry_attempt.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                *self.retry_attempt.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                self._emit(AgentSessionEvent::AutoRetryEnd {
                    success: false,
                    attempt,
                    final_error: Some("Retry cancelled".to_string()),
                });
                return false;
            }
        }

        true
    }

    /// Check if compaction is needed and run it.
    /// Called after agent_end and before prompt submission.
    /// Matches TS _checkCompaction().
    async fn _check_compaction(
        &self,
        assistant_message: &AgentMessage,
        skip_aborted_check: bool,
    ) -> bool {
        // Check compaction settings
        if !self
            .compaction_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .compact_on_threshold
        {
            return false;
        }

        if let AgentMessage::Assistant {
            stop_reason,
            provider,
            model,
            ..
        } = assistant_message
        {
            // Skip if message was aborted (user cancelled) - unless skip_aborted_check is false
            if skip_aborted_check
                && stop_reason == &Some(pi_agent_core::pi_ai_types::StopReason::Aborted)
            {
                return false;
            }

            // Skip overflow check if the message came from a different model.
            // This handles the case where user switched from a smaller-context model
            // to a larger-context model - the overflow error from the old model
            // should not trigger compaction for the new model.
            let current_model = self.agent.model().await;
            let same_model = current_model.provider == *provider && current_model.id == *model;

            // Skip compaction checks if this assistant message is older than the latest
            // compaction boundary. This prevents a stale pre-compaction usage/error
            // from retriggering compaction on the first prompt after compaction.
            let branch_entries = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_branch(None);
            let latest_compaction_ts = branch_entries.iter().rev().find_map(|e| {
                if let crate::core::session_manager::SessionEntry::Compaction {
                    timestamp, ..
                } = e
                {
                    Some(timestamp.clone())
                } else {
                    None
                }
            });
            if let Some(ref compaction_ts) = latest_compaction_ts {
                if let AgentMessage::Assistant {
                    timestamp: msg_ts, ..
                } = assistant_message
                {
                    if *msg_ts as f64 <= compaction_ts.parse::<f64>().unwrap_or(0.0) {
                        return false;
                    }
                }
            }

            if same_model {
                let context_window = current_model.context_window;
                // Check for context overflow (matching TS isContextOverflow:
                // error-message patterns, silent usage overflow, and
                // length-stop overflow).
                if context_window > 0 {
                    let (is_overflow, recoverable_length) = match assistant_message {
                        AgentMessage::Assistant {
                            content,
                            api,
                            provider,
                            model,
                            usage,
                            stop_reason,
                            error_message,
                            timestamp,
                        } => {
                            let msg = pi_agent_core::pi_ai_types::AssistantMessage {
                                provider_thinking_level: None,
                                content: content.clone(),
                                api: api.clone(),
                                provider: provider.clone(),
                                model: model.clone(),
                                response_model: None,
                                response_id: None,
                                diagnostics: None,
                                usage: usage.clone(),
                                stop_reason: stop_reason
                                    .clone()
                                    .unwrap_or(pi_agent_core::pi_ai_types::StopReason::Stop),
                                error_message: error_message.clone(),
                                raw_stop_reason: None,
                                end_turn: None,
                                timestamp: *timestamp,

                                deferred: None,
                            };
                            (
                                pi_agent_core::pi_ai::utils::overflow::is_context_overflow(
                                    &msg,
                                    Some(context_window),
                                ),
                                // v0.87.1 also recovers a `length` stop that
                                // ended below the model's intended output
                                // limit (one bounded compact-and-retry).
                                pi_agent_core::pi_ai::utils::overflow::is_recoverable_length(
                                    &msg,
                                    current_model.max_tokens,
                                ),
                            )
                        }
                        _ => (false, false),
                    };

                    if is_overflow || recoverable_length {
                        let will_retry =
                            stop_reason != &Some(pi_agent_core::pi_ai_types::StopReason::Stop);

                        if !will_retry {
                            return self._run_auto_compaction("overflow", false).await;
                        }

                        if *self
                            .overflow_recovery_attempted
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                        {
                            self._emit(AgentSessionEvent::CompactionEnd {
                                reason: CompactionReason::Overflow,
                                result: None,
                                aborted: false,
                                will_retry: false,
                                error_message: Some(
                                    "Context overflow recovery failed after one compact-and-retry attempt. \
                                     Try reducing context or switching to a larger-context model."
                                        .to_string(),
                                ),
                            });
                            return false;
                        }

                        *self
                            .overflow_recovery_attempted
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                        // Remove the error message from agent state
                        let msgs = self.agent.messages().await;
                        if msgs.last().map(|m| m.role()) == Some("assistant") {
                            let mut truncated = msgs;
                            truncated.pop();
                            self.agent.set_initial_messages(truncated).await;
                        }
                        return self._run_auto_compaction("overflow", will_retry).await;
                    }
                }
            }
        }

        // Threshold-based compaction
        let total_tokens = self.check_auto_compact().await;
        if total_tokens {
            return self._run_auto_compaction("threshold", false).await;
        }

        false
    }

    /// Run auto-compaction with events.
    /// Matches TS _runAutoCompaction().
    async fn _run_auto_compaction(&self, reason: &str, will_retry: bool) -> bool {
        let compaction_reason = match reason {
            "overflow" => CompactionReason::Overflow,
            "threshold" => CompactionReason::Threshold,
            _ => CompactionReason::Threshold,
        };

        // compaction_start is emitted inside compact() (matching TS: manual
        // compact() emits it at the top; _runAutoCompaction emits it after
        // preparation succeeds, which compact() re-checks).

        let (tx, rx) = tokio::sync::watch::channel(false);
        *self
            .auto_compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);

        // Auto path must NOT use the full `compact()` wrapper (disconnect/abort/
        // wait-for-idle): `is_agent_run_active` is still set here, so `abort()`
        // would wait for idle forever and the ACP `session/prompt` reply would
        // never be sent. Matches TS `_runAutoCompaction` (calls `compact()` directly).
        match self
            ._compact_inner(None, compaction_reason, will_retry, Some(&rx))
            .await
        {
            Ok(_summary) => {
                // Check if aborted
                if *rx.borrow() {
                    self._emit(AgentSessionEvent::CompactionEnd {
                        reason: compaction_reason,
                        result: None,
                        aborted: true,
                        will_retry: false,
                        error_message: None,
                    });
                    return false;
                }

                self._emit(AgentSessionEvent::CompactionEnd {
                    reason: compaction_reason,
                    result: None,
                    aborted: false,
                    will_retry,
                    error_message: None,
                });
                true
            }
            Err(e) => {
                // Preparation not possible (nothing to compact / already
                // compacted): TS `_runAutoCompaction` returns false without
                // emitting an event.
                if e == "Nothing to compact (session too small)" || e == "Already compacted" {
                    return false;
                }
                // An extension cancelling compaction is an abort, not a failure
                // (matching TS _runAutoCompaction which emits aborted: true).
                let aborted = e == "Compaction cancelled by extension";
                self._emit(AgentSessionEvent::CompactionEnd {
                    reason: compaction_reason,
                    result: None,
                    aborted,
                    will_retry: false,
                    error_message: if aborted {
                        None
                    } else {
                        Some(format!("Compaction failed: {e}"))
                    },
                });
                false
            }
        }
    }

    pub async fn add_user_message(&mut self, mut content: Vec<ContentBlock>) {
        // Normalize empty content at ingestion boundary
        if content.is_empty() {
            content = vec![ContentBlock::Text {
                text: String::new(),
                text_signature: None,
            }];
        }

        // Used by the interaction loop to preserve prompt through session refresh
        let text: String = content
            .iter()
            .filter_map(|block| {
                if let ContentBlock::Text { text, .. } = block {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<&str>>()
            .join("\n");

        // Dispatch before_agent_start to extensions before the agent loop starts.
        // Extensions can cancel the agent start or modify the system prompt.
        if let Some(ref registry) = self.extension_registry {
            let (state_messages, state_system_prompt) = self
                .agent
                .with_state(|s| (s.messages.clone(), s.system_prompt.clone()))
                .await;
            // Extract images from content blocks for extension dispatch
            let images: Vec<ContentBlock> = content
                .iter()
                .filter(|b| matches!(b, ContentBlock::Image { .. }))
                .cloned()
                .collect();
            let images_ref = if images.is_empty() {
                None
            } else {
                Some(images.as_slice())
            };
            let base_prompt = self
                .base_system_prompt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let result = crate::core::extensions::dispatcher::dispatch_before_agent_start(
                crate::core::extensions::dispatcher::DispatchBeforeAgentStartParams {
                    registry,
                    system_prompt: &base_prompt,
                    messages: &state_messages,
                    images: images_ref,
                    system_prompt_options: None,
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await;
            if result.cancelled {
                return;
            }
            // Apply the modified system prompt from extensions
            if result.system_prompt != state_system_prompt {
                self.agent.set_system_prompt(result.system_prompt).await;
            }
        }

        let timestamp = chrono::Utc::now().timestamp_millis();
        let message = AgentMessage::User { content, timestamp };
        // User message is persisted by the event subscriber on MessageEnd
        if let Ok(mut mgr) = self.session_manager.lock() {
            mgr.set_run_prompt(&text);
        }
        self.agent.process(vec![message]).await.ok();
    }

    // =========================================================================
    // Model Management
    // =========================================================================

    /// Set the model on the agent, matching the original setModel().
    /// Persists to session and settings, re-clamps thinking level, and emits events.
    /// Switch the session's model.
    ///
    /// The change is session-scoped unless `persist` is true, matching TS
    /// `setModel(model, { persist })` after #8356: only an explicit settings
    /// action rewrites the global defaults.
    pub async fn set_model(&self, model: Model, persist: bool) -> Result<(), String> {
        // Check auth before setting model, matching TS _modelRuntime.checkAuth()
        let auth_result = self.model_registry.get_api_key_and_headers(&model).await?;
        if !auth_result.ok {
            return Err(format!(
                "No API key configured for provider '{}'. Set the appropriate environment variable or configure it via /login.",
                model.provider
            ));
        }

        let model_id = model.id.clone();
        let model_provider = model.provider.clone();
        let previous_model_snapshot = self.agent.model().await;
        let previous_model_id = previous_model_snapshot.id.clone();
        let previous_model = if previous_model_id.is_empty() {
            None
        } else {
            Some(previous_model_id.clone())
        };
        // Write through the shared state — `state()` returns a clone.
        self.agent.set_model(model.clone()).await;

        // Persist to session (matching TS sessionManager.appendModelChange)
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_model_change(&model_provider, &model_id);

        if persist {
            // Only an explicit settings action rewrites the global defaults
            // (TS #8356).
            if let Ok(mut sm) = self.settings_manager.lock() {
                sm.set_default_model_and_provider(&model_provider, &model_id);
            }
        }

        // Re-clamp thinking level for new model's capabilities; a per-model
        // default for the target takes priority over the session's carry-over
        // (TS #8356).
        self.set_thinking_level(
            &self
                ._get_thinking_level_for_model_switch(None, Some(&model))
                .await,
            false,
        )
        .await;

        // Dispatch model_select to extensions (matching TS _emitModelSelect
        // which skips when modelsAreEqual(previous, next)).
        // Note: TS only sends model_select to extension runner, not as session event
        let same_model = previous_model.as_deref() == Some(model_id.as_str())
            && previous_model_snapshot.provider == model_provider;
        if !same_model {
            if let Some(ref registry) = self.extension_registry {
                crate::core::extensions::dispatcher::dispatch_model_select(
                    crate::core::extensions::dispatcher::DispatchModelSelectParams {
                        registry,
                        model: &model_id,
                        previous_model: previous_model.as_deref(),
                        source: "set",
                        ext_ctx: &self.ext_ctx,
                    },
                )
                .await;
            }
        }
        Ok(())
    }

    /// Thinking level to use when switching models (TS
    /// `_getThinkingLevelForModelSwitch`): an explicit level wins, then the
    /// target model's per-model override, then the global default, then the
    /// level the session already carries.
    async fn _get_thinking_level_for_model_switch(
        &self,
        explicit_level: Option<&str>,
        target_model: Option<&Model>,
    ) -> String {
        if let Some(level) = explicit_level {
            return level.to_string();
        }
        // Resolve from settings without holding the lock across the await.
        let from_settings = {
            let settings = self
                .settings_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            target_model
                .and_then(|model| {
                    settings
                        .get_model_thinking_level(&model.provider, &model.id)
                        .map(std::string::ToString::to_string)
                })
                .or_else(|| {
                    settings
                        .get_default_thinking_level()
                        .map(std::string::ToString::to_string)
                })
        };
        if let Some(level) = from_settings {
            return level;
        }
        self.agent.thinking_level().await
    }

    /// Set the thinking level on the agent.
    /// Set the thinking level, clamped to the model's capabilities.
    ///
    /// Session-scoped unless `persist` is true (TS
    /// `setThinkingLevel(level, { persist })`, #8356).
    pub async fn set_thinking_level(&self, level: &str, persist: bool) {
        let model = self.agent.model().await;
        let available = pi_agent_core::pi_ai_types::get_supported_thinking_levels(&model);
        let effective = if available.contains(&level) {
            level.to_string()
        } else {
            pi_agent_core::pi_ai_types::clamp_thinking_level(&model, level)
        };
        let previous_level = self.agent.thinking_level().await;
        let is_changing = effective != previous_level;

        // Write through the shared state — `state()` returns a clone. The
        // level applies either way; only the persistence and the notification
        // depend on whether it actually changed (TS `setThinkingLevel`).
        self.agent.set_thinking_level(effective.clone()).await;

        // Only an explicit settings action rewrites the global default
        // (TS #8356) — it happens even when the level did not change.
        if persist {
            if let Ok(mut sm) = self.settings_manager.lock() {
                sm.set_default_thinking_level(&effective);
            }
        }

        if is_changing {
            // Persist to session (matching TS sessionManager.appendThinkingLevelChange)
            self.session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append_thinking_level_change(&effective);

            // Emit thinking_level_changed event (matching TS _emit)
            self._emit(AgentSessionEvent::ThinkingLevelChanged {
                level: effective.clone(),
            });

            // Dispatch thinking_level_select to extensions
            if let Some(ref registry) = self.extension_registry {
                crate::core::extensions::dispatcher::dispatch_thinking_level_select(
                    crate::core::extensions::dispatcher::DispatchThinkingLevelSelectParams {
                        registry,
                        level: &effective,
                        previous_level: &previous_level,
                        ext_ctx: &self.ext_ctx,
                    },
                )
                .await;
            }
        }
    }

    /// Get available thinking levels for the current model, matching TS.
    pub async fn get_available_thinking_levels(&self) -> Vec<&'static str> {
        let model = self.agent.model().await;
        pi_agent_core::pi_ai_types::get_supported_thinking_levels(&model)
    }

    /// Check if the current model supports thinking/reasoning, matching TS.
    pub async fn supports_thinking(&self) -> bool {
        self.agent.model().await.reasoning
    }

    /// Cycle to the next thinking level, matching TS cycleThinkingLevel().
    /// Returns the new level, or None if the model doesn't support thinking.
    pub async fn cycle_thinking_level(&self) -> Option<String> {
        if !self.supports_thinking().await {
            return None;
        }
        let levels = self.get_available_thinking_levels().await;
        let current = self.agent.thinking_level().await;
        // TS uses levels.indexOf(this.thinkingLevel): -1 (not found) wraps to
        // the first level via (-1 + 1) % len == 0.
        let next_idx = match levels.iter().position(|&l| l == current) {
            Some(i) => (i + 1) % levels.len(),
            None => 0,
        };
        let next = levels[next_idx].to_string();
        self.set_thinking_level(&next, false).await;
        Some(next)
    }

    /// Cycle through scoped models, matching the original cycleModel().
    /// Sets the model on the agent, persists to session and settings, re-clamps thinking level.
    /// Returns the new model and thinking level, and whether it's a scoped model.
    pub async fn cycle_model(
        &self,
        direction: &str,
    ) -> Option<(Model, Option<ThinkingLevel>, bool)> {
        // Scoped models (from --models flag) take precedence, otherwise cycle
        // through all available models (matching TS cycleModel()).
        if !self.scoped_models.is_empty() {
            return self._cycle_scoped_model(direction).await;
        }
        self._cycle_available_model(direction).await
    }

    /// Cycle through scoped models, matching TS `_cycleScopedModel()`.
    async fn _cycle_scoped_model(
        &self,
        direction: &str,
    ) -> Option<(Model, Option<ThinkingLevel>, bool)> {
        if self.scoped_models.is_empty() {
            return None;
        }

        let current_model = self.agent.model().await;
        let current_idx = self
            .scoped_models
            .iter()
            .position(|(m, _)| m.provider == current_model.provider && m.id == current_model.id);

        let new_idx = match (current_idx, direction) {
            (Some(i), "forward") => (i + 1) % self.scoped_models.len(),
            (Some(i), "backward") => {
                if i == 0 {
                    self.scoped_models.len() - 1
                } else {
                    i - 1
                }
            }
            (None, _) | (_, _) => 0,
        };

        let (model, thinking_level) = self.scoped_models[new_idx].clone();
        let model_id = model.id.clone();
        let model_provider = model.provider.clone();

        // Set model on agent state (matching TS _cycleScopedModel)
        let previous_model_id = self.agent.model().await.id;
        let previous_model = if previous_model_id.is_empty() {
            None
        } else {
            Some(previous_model_id.clone())
        };
        // Write through the shared state — `state()` returns a clone.
        self.agent.set_model(model.clone()).await;

        // Persist to session (matching TS sessionManager.appendModelChange)
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_model_change(&model_provider, &model_id);

        // Persist to settings (matching TS settingsManager.setDefaultModelAndProvider)
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_default_model_and_provider(&model_provider, &model_id);
        }

        // Apply thinking level (matching TS setThinkingLevel call in _cycleScopedModel)
        let tl = self
            ._get_thinking_level_for_model_switch(thinking_level.as_deref(), None)
            .await;
        self.set_thinking_level(&tl, false).await;
        // TS returns this.thinkingLevel (the clamped current value).
        let effective_tl = self.agent.thinking_level().await;

        // Dispatch model_select to extensions (matching TS _emitModelSelect)
        // Note: TS only sends model_select to extension runner, not as session event
        if let Some(ref registry) = self.extension_registry {
            crate::core::extensions::dispatcher::dispatch_model_select(
                crate::core::extensions::dispatcher::DispatchModelSelectParams {
                    registry,
                    model: &model_id,
                    previous_model: previous_model.as_deref(),
                    source: "cycle",
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await;
        }

        Some((model, Some(effective_tl), true))
    }

    /// Cycle through all available models, matching TS `_cycleAvailableModel()`.
    async fn _cycle_available_model(
        &self,
        direction: &str,
    ) -> Option<(Model, Option<ThinkingLevel>, bool)> {
        let available_models = self.model_registry.models_snapshot();
        if available_models.len() <= 1 {
            return None;
        }

        let current_model = self.agent.model().await;
        let current_idx = available_models
            .iter()
            .position(|m| m.provider == current_model.provider && m.id == current_model.id)
            .unwrap_or(0);
        let len = available_models.len();
        let next_idx = match direction {
            "forward" => (current_idx + 1) % len,
            "backward" => (current_idx + len - 1) % len,
            _ => (current_idx + 1) % len,
        };
        let next_model = available_models[next_idx].clone();
        let model_id = next_model.id.clone();
        let model_provider = next_model.provider.clone();
        let previous_model_id = current_model.id.clone();
        let previous_model = if previous_model_id.is_empty() {
            None
        } else {
            Some(previous_model_id)
        };

        // Apply model (matching TS _cycleAvailableModel)
        self.agent.set_model(next_model.clone()).await;
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_model_change(&model_provider, &model_id);
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_default_model_and_provider(&model_provider, &model_id);
        }

        // Re-clamp thinking level for the new model's capabilities.
        let tl = self._get_thinking_level_for_model_switch(None, None).await;
        self.set_thinking_level(&tl, false).await;
        let effective_tl = self.agent.thinking_level().await;

        // Dispatch model_select to extensions (matching TS _emitModelSelect)
        if let Some(ref registry) = self.extension_registry {
            crate::core::extensions::dispatcher::dispatch_model_select(
                crate::core::extensions::dispatcher::DispatchModelSelectParams {
                    registry,
                    model: &model_id,
                    previous_model: previous_model.as_deref(),
                    source: "cycle",
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await;
        }

        Some((next_model, Some(effective_tl), false))
    }

    // =========================================================================
    // Compaction
    // =========================================================================

    /// Check whether compaction should be triggered, matching the original shouldCompact().
    pub fn check_should_compact(&self, total_tokens: u64, context_window: u64) -> bool {
        use crate::core::compaction;
        let settings = self
            .compaction_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        compaction::should_compact(total_tokens, context_window, &settings)
    }

    /// Check whether compaction should be triggered, using the provider-reported
    /// usage when available (matching TS `_checkCompaction` Case 3).
    ///
    /// TS prefers `calculateContextTokens(assistantMessage.usage)` as the real
    /// context size and only falls back to `estimateContextTokens(messages)`
    /// when the assistant message errored or carried zero usage. Using the
    /// chars/4 estimate unconditionally fired threshold compaction at a point
    /// that could differ substantially from the original.
    pub async fn check_auto_compact(&self) -> bool {
        use crate::core::compaction;

        let (model, total_tokens) = self
            .agent
            .with_state(|s| {
                (
                    s.model.clone(),
                    compaction::compaction_trigger_tokens(&s.messages),
                )
            })
            .await;
        let context_window = model.context_window.max(1);

        // Per-model budgets apply to the model the session is on
        // (TS `getCompactionSettings(this.model)`).
        let settings = self
            .compaction_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .for_model(&model.provider, &model.id);
        compaction::should_compact(total_tokens, context_window, &settings)
    }

    /// Trigger compaction, matching the original compact().
    /// Returns a summary string on success.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
    ) -> Result<crate::core::compaction::CompactionResult, String> {
        // Disconnect from agent events and abort any in-progress run
        // before compacting (matching TS compact() which calls
        // _disconnectFromAgent() then abort() so the abort's agent_end
        // isn't processed / persisted).
        self._disconnect_from_agent().await;
        self.request_abort();
        self.abort().await;
        // Manual-compaction abort signal (TS `_compactionAbortController`): makes
        // `is_compacting()` true, lets `abort_compaction()` cancel it, and makes
        // `prompt()` throw while it runs. The summarization call isn't cancellable
        // mid-flight; the signal is checked after it (matching TS).
        let (tx, rx) = tokio::sync::watch::channel(false);
        *self
            .compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
        // TS manual compact() emits compaction_start at the top, before
        // preparation (the auto paths emit it from `_compact_inner` after
        // preparation succeeds).
        self._emit(AgentSessionEvent::CompactionStart {
            reason: CompactionReason::Manual,
        });
        let result = self
            ._compact_inner(
                custom_instructions,
                CompactionReason::Manual,
                false,
                Some(&rx),
            )
            .await;
        let aborted = *rx.borrow();
        // Clear before emitting compaction_end so listeners see
        // isCompacting == false (matching TS #3852cb2b8).
        self.compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Emit compaction_end (matching TS compact()'s finally-block emit;
        // the auto path emits its own).
        let (result_value, error_message) = match &result {
            Ok(r) => (Some(r.clone()), None),
            Err(e) => (None, Some(e.clone())),
        };
        self._emit(AgentSessionEvent::CompactionEnd {
            reason: CompactionReason::Manual,
            result: result_value,
            aborted,
            will_retry: false,
            error_message,
        });
        // Reconnect (matching TS _reconnectToAgent() in the finally block).
        self._reconnect_to_agent().await;
        if aborted {
            return Err("Compaction cancelled".to_string());
        }
        result
    }

    /// The actual compaction logic (see `compact` for the
    /// disconnect/abort/reconnect wrapper). `reason` is the compaction reason
    /// reported in the `compaction_start` event (manual vs overflow vs
    /// threshold).
    async fn _compact_inner(
        &self,
        custom_instructions: Option<&str>,
        reason: CompactionReason,
        will_retry: bool,
        abort: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<crate::core::compaction::CompactionResult, String> {
        use crate::core::compaction;

        let path_entries = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_branch(None);

        // Per-model budgets apply to the model the session is on
        // (TS `getCompactionSettings(this.model)`); drop the lock before
        // awaiting agent state.
        let compaction_settings = {
            let base = {
                let settings = self
                    .compaction_settings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                settings.clone()
            };
            let model = self.agent.model().await;
            base.for_model(&model.provider, &model.id)
        };

        // Prepare compaction from the session branch (matching TS
        // `prepareCompaction`). Returns None when nothing can be compacted;
        // distinguish "already compacted" from "too small" like TS.
        let prepared = match compaction::prepare_compaction(&path_entries, &compaction_settings) {
            Some(p) => p,
            None => {
                let already_compacted = path_entries.last().is_some_and(|e| {
                    matches!(
                        e,
                        crate::core::session_manager::SessionEntry::Compaction { .. }
                    )
                });
                return Err(if already_compacted {
                    "Already compacted".to_string()
                } else {
                    "Nothing to compact (session too small)".to_string()
                });
            }
        };
        let total_tokens = prepared.tokens_before;

        // TS dispatches `session_before_compact` **after** `prepareCompaction`
        // and passes the whole preparation, the branch entries, the custom
        // instructions and the abort signal; a handler may cancel or supply the
        // compaction content itself.
        let mut extension_compaction: Option<crate::core::compaction::CompactionResult> = None;
        let mut from_extension = false;
        if let Some(ref registry) = self.extension_registry {
            let event = pi_extension_api::SessionBeforeCompactEvent {
                reason: reason.to_string(),
                will_retry,
                preparation: serde_json::to_value(&prepared).unwrap_or(serde_json::Value::Null),
                branch_entries: path_entries
                    .iter()
                    .map(|entry| serde_json::to_value(entry).unwrap_or(serde_json::Value::Null))
                    .collect(),
                custom_instructions: custom_instructions.map(str::to_string),
                abort: abort.cloned(),
            };
            match crate::core::extensions::dispatcher::dispatch_session_before_compact(
                registry,
                &event,
                &self.ext_ctx,
            )
            .await
            {
                Ok(Some(result)) => {
                    if let Some(value) = result.compaction {
                        let parsed: crate::core::compaction::CompactionResult =
                            serde_json::from_value(value).map_err(|e| {
                                format!("extension returned an invalid compaction result: {e}")
                            })?;
                        extension_compaction = Some(parsed);
                        from_extension = true;
                    }
                }
                Ok(None) => {}
                Err(e) => return Err(e),
            }
        }

        // Emit compaction_start once the run is actually going to happen.
        // Manual `compact()` emits it at the top before preparation; the auto
        // paths emit it here, after preparation succeeds (matching TS
        // `_runAutoCompaction`).
        if reason != CompactionReason::Manual {
            self._emit(AgentSessionEvent::CompactionStart { reason });
        }

        // Retry/summarization reason reported by the retry events: the real
        // trigger, matching TS `{ source: "compaction", reason }`.
        let retry_reason = reason.to_string();

        // Generate the summary (matching TS `compact()`): a single history
        // summary, or - for split turns - a history summary plus a separate
        // turn-prefix summary that are merged. An extension-supplied compaction
        // short-circuits the summarizer (TS `if (extensionCompaction)`).
        let history_text = if extension_compaction.is_some() {
            String::new()
        } else if prepared.messages_to_summarize.is_empty() {
            "No prior history.".to_string()
        } else {
            let prompt = compaction::build_summarization_prompt(
                &prepared.messages_to_summarize,
                prepared.previous_summary.as_deref(),
                custom_instructions,
            );
            self._summarize_for_compaction(
                prompt,
                prepared.messages_to_summarize.len(),
                &retry_reason,
            )
            .await
        };

        let summary = if let Some(compaction) = &extension_compaction {
            compaction.summary.clone()
        } else if prepared.is_split_turn && !prepared.turn_prefix_messages.is_empty() {
            let prefix_prompt =
                compaction::build_turn_prefix_summarization_prompt(&prepared.turn_prefix_messages);
            let prefix_text = self
                ._summarize_for_compaction(
                    prefix_prompt,
                    prepared.turn_prefix_messages.len(),
                    &retry_reason,
                )
                .await;
            format!(
                "{}\n\n---\n\n**Turn Context (split turn):**\n\n{}",
                history_text, prefix_text
            )
        } else {
            history_text
        };

        // v0.87.1 appends the file-operation lists to the summary and stores
        // them in `details` for cumulative file tracking.
        let mut read_files = prepared.file_ops.read_files.clone();
        let mut modified_files = prepared.file_ops.modified_files.clone();
        read_files.sort();
        modified_files.sort();
        read_files.retain(|file| !modified_files.contains(file));
        let summary = format!(
            "{}{}",
            summary,
            crate::core::compaction::format_file_operations(&read_files, &modified_files)
        );

        let first_kept_entry_id = match &extension_compaction {
            Some(compaction) => compaction.first_kept_entry_id.clone(),
            None => prepared.first_kept_entry_id.clone().unwrap_or_default(),
        };
        let extension_usage = extension_compaction
            .as_ref()
            .and_then(|compaction| compaction.usage.clone());

        // Record compaction in session manager with the real first-kept entry
        // UUID (matching TS `sessionManager.appendCompaction`).
        {
            let mut mgr = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mgr.append_compaction(
                &summary,
                Some(&first_kept_entry_id),
                total_tokens,
                None,
                Some(from_extension).filter(|from| *from),
                extension_usage.clone(),
            );
        }

        // Rebuild the in-memory agent context from the new session context,
        // matching TS `this.agent.state.messages = sessionManager.buildSessionContext().messages`.
        // Without this the transcript never shrinks, so the next turn
        // re-triggers compaction and token usage is not actually reduced.
        let (context_messages, estimated_tokens_after) = {
            let mgr = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ctx_entries = mgr.build_context_entries();
            let msgs: Vec<AgentMessage> = ctx_entries
                .iter()
                .flat_map(compaction::session_entry_to_context_messages)
                .collect();
            let est = compaction::estimate_agent_messages_tokens(&msgs);
            (msgs, est)
        };
        self.agent.set_initial_messages(context_messages).await;

        // Dispatch session_compact to extensions after compaction.
        if let Some(ref registry) = self.extension_registry {
            crate::core::extensions::dispatcher::dispatch_session_compact(
                crate::core::extensions::dispatcher::DispatchSessionCompactParams {
                    registry,
                    summary: &summary,
                    tokens_before: total_tokens,
                    ext_ctx: &self.ext_ctx,
                },
            )
            .await;
        }

        Ok(crate::core::compaction::CompactionResult {
            summary,
            first_kept_entry_id,
            tokens_before: total_tokens,
            estimated_tokens_after: Some(estimated_tokens_after),
            usage: extension_usage,
            details: Some(crate::core::compaction::CompactionDetails {
                read_files,
                modified_files,
            }),
        })
    }

    /// Run a single compaction summarization LLM call, honoring the configured
    /// retry policy (matching TS `completeSummarization`). Returns the summary
    /// text, or a fallback string when no stream function is available.
    async fn _summarize_for_compaction(
        &self,
        summarization_prompt: String,
        fallback_message_count: usize,
        reason: &str,
    ) -> String {
        use crate::core::compaction;

        let Some(stream_fn) = self.agent.get_stream_fn() else {
            return format!("Compacted {} messages", fallback_message_count);
        };

        let model = self.agent.model().await;
        let llm_context = pi_agent_core::pi_ai_types::Context {
            system_prompt: Some(compaction::SUMMARIZATION_SYSTEM_PROMPT.to_string()),
            messages: vec![pi_agent_core::pi_ai_types::Message::User {
                content: vec![pi_agent_core::pi_ai_types::ContentBlock::text(
                    &summarization_prompt,
                )],
                timestamp: chrono::Utc::now().timestamp_millis(),
            }],
            tools: None,
        };

        // Retry policy from settings (match TS settingsManager.getRetrySettings()).
        let retry_settings = self
            .settings_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_retry_settings();
        let retry_policy = pi_agent_core::pi_ai_types::RetryPolicy {
            enabled: retry_settings.enabled.unwrap_or(true),
            max_retries: retry_settings.max_retries.unwrap_or(0),
            base_delay_ms: retry_settings.base_delay_ms.unwrap_or(1000),
            max_agent_delay_ms: Some(retry_settings.max_agent_delay_ms()),
        };
        let callbacks = self._summarization_retry_callbacks("compaction", Some(reason.to_string()));

        let produce = || {
            let stream_fn = stream_fn.clone();
            let model = model.clone();
            let llm_context = llm_context.clone();
            async move {
                // Summaries are standalone requests: fresh routing session ID
                // + cacheRetention "none" (match TS #6618).
                let fn_options = pi_agent_core::types::StreamFnOptions {
                    cache_retention: Some(pi_agent_core::pi_ai_types::CacheRetention::None),
                    session_id: Some(pi_agent_core::pi_ai_types::uuid_v7()),
                    ..Default::default()
                };
                consume_stream_to_message(stream_fn, model, llm_context, fn_options).await
            }
        };
        let result = pi_agent_core::pi_ai_types::retry_assistant_call(
            produce,
            Some(retry_policy),
            None,
            Some(&callbacks),
        )
        .await;

        let mut full_text = String::new();
        for block in &result.content {
            if let pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } = block {
                full_text.push_str(text);
            }
        }
        if full_text.trim().is_empty() {
            format!(
                "Compacted {} messages (summary generation unavailable)",
                fallback_message_count
            )
        } else {
            full_text
        }
    }

    // =========================================================================
    // Context Handoff / Reset
    // =========================================================================

    /// 开启新上下文（pi-rs 扩展，对膔 Durable 的 reset + handoff）：
    /// 之后的模型请求不再看到之前的对话，只留下 system 基线加可选交接
    /// 说明 `note`（作为新上下文的第一条用户消息）。
    ///
    /// 与会话文件的一致性：写入一条 `context_reset` 条目，所以重新打开
    /// 会话（包括崩溃后重建）会从同一个新上下文开始；旧条目仍留在 JSONL
    /// 里供审阅/分支。
    ///
    /// 拒绝在 run 进行中或压缩进行中调用（先 abort / 等 settled）；队列里
    /// 待发的输入保留不动。
    pub async fn reset_context(&self, note: Option<&str>) -> Result<(), String> {
        if self.is_streaming().await || self.is_compacting() {
            return Err(
                "Cannot reset the context while a run or compaction is in progress. Wait for the run to settle (or abort it) first."
                    .to_string(),
            );
        }
        let handoff = note.map(|note| AgentMessage::User {
            content: vec![ContentBlock::text(format!(
                "{}\n{note}",
                crate::core::session_manager::CONTEXT_HANDOFF_PREFIX
            ))],
            timestamp: chrono::Utc::now().timestamp_millis(),
        });
        // 先换内存里的上下文：被拒（run 抢跑）时不该已经往会话文件里写了边界。
        self.agent.reset_messages(handoff).await?;
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_context_reset(note);
        self._emit(AgentSessionEvent::ContextReset {
            note: note.map(str::to_string),
        });
        Ok(())
    }

    // =========================================================================
    // Tree Navigation
    // =========================================================================

    /// Navigate the session tree, matching the original navigateTree().
    /// `direction` can be "up", "down", "root", or an entry ID.
    ///
    /// Returns `false` without navigating while a run or a compaction is in
    /// flight: navigating then would race the compaction and replace its
    /// progress (TS #9179 rejects those with an error; the caller reports it).
    pub async fn navigate_tree(&self, direction: &str) -> bool {
        if *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            || self.is_compacting()
        {
            return false;
        }

        // Dispatch session_before_tree event to extensions
        if let Some(ref registry) = self.extension_registry {
            crate::core::extensions::dispatcher::dispatch_session_before_tree(
                registry,
                direction,
                &self.ext_ctx,
            )
            .await;
        }

        let result = {
            let mut mgr = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match direction {
                "up" | "parent" => mgr.navigate_to_parent(),
                "root" => {
                    // Navigate to the first entry (root)
                    let first_id = mgr.get_entries().first().map(|e| e.id().to_string());
                    if let Some(id) = first_id {
                        mgr.navigate_to(&id)
                    } else {
                        false
                    }
                }
                _ => {
                    // Treat as an entry ID
                    mgr.navigate_to(direction)
                }
            }
        };

        // Dispatch session_tree event to extensions (fire-and-forget)
        if let Some(ref registry) = self.extension_registry {
            registry
                .hook_runner()
                .fire_tree(None, None, Some(&self.ext_ctx))
                .await;
        }

        result
    }

    /// Get the session tree, matching the original getTree().
    pub fn get_tree(&self) -> Vec<crate::core::session_manager::SessionTreeNode> {
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_tree()
    }

    // =========================================================================
    // Custom Messages
    // =========================================================================

    /// Send a custom message (for extensions), matching the original sendCustomMessage().
    /// Send a custom message, matching TS sendCustomMessage().
    /// Supports `triggerTurn` and `deliverAs` options.
    pub async fn send_custom_message(
        &self,
        custom_type: &str,
        content: &str,
        options: Option<CustomMessageOptions>,
    ) {
        let opts = options.unwrap_or_default();
        let timestamp = chrono::Utc::now().timestamp_millis();
        let message = AgentMessage::User {
            content: vec![ContentBlock::text(content)],
            timestamp,
        };

        // deliverAs="nextTurn" → queue for next prompt()
        if opts.deliver_as.as_deref() == Some("nextTurn") {
            self.pending_next_turn_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message);
            return;
        }

        // If streaming, use steer/followUp
        if *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            if opts.deliver_as.as_deref() == Some("followUp") {
                self.agent.follow_up(message).await;
            } else {
                self.agent.steer(message).await;
            }
            return;
        }

        // Not streaming: persist and optionally trigger a turn
        self.session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append_custom_message_entry(
                custom_type,
                serde_json::to_value(&message).unwrap_or_default(),
                true,
                None,
            );

        if opts.trigger_turn {
            self.agent.process(vec![message]).await.ok();
        } else {
            // Just append to messages and emit events. Write through the
            // shared state — `state()` returns a clone.
            self.agent.update_state(|s| s.messages.push(message)).await;
        }
    }

    // =========================================================================
    // Streaming Queue Management
    // =========================================================================

    /// Queue a steering message (interrupts current stream), matching TS steer().
    /// Supports optional image attachments.
    /// Queue a steering message (interrupts the current stream), matching TS
    /// `steer()`. Errors if the text is an extension command (cannot be
    /// queued, matching TS `_throwIfExtensionCommand`). Expands skill commands
    /// and prompt templates before queueing.
    pub async fn steer(&self, text: &str, images: Option<Vec<ContentBlock>>) -> Result<(), String> {
        // Extension `input` handlers run before queueing (TS #8718: direct
        // steer/follow_up must not bypass them).
        let Some((text, images)) = self.dispatch_queued_input(text, images).await? else {
            return Ok(());
        };
        let text = text.as_str();
        if text.starts_with('/') {
            self._throw_if_extension_command(text)?;
        }
        let expanded_text = self._expand_skill_command(text);
        let expanded_text = crate::core::prompt_templates::expand_prompt_template(
            &expanded_text,
            &self.prompt_templates(),
        );
        self._queue_steer(&expanded_text, images).await;
        Ok(())
    }

    /// Queue a follow-up message (waits for the current stream), matching TS
    /// `followUp()`. Errors on extension commands; expands skills/templates.
    pub async fn follow_up(
        &self,
        text: &str,
        images: Option<Vec<ContentBlock>>,
    ) -> Result<(), String> {
        let Some((text, images)) = self.dispatch_queued_input(text, images).await? else {
            return Ok(());
        };
        let text = text.as_str();
        if text.starts_with('/') {
            self._throw_if_extension_command(text)?;
        }
        let expanded_text = self._expand_skill_command(text);
        let expanded_text = crate::core::prompt_templates::expand_prompt_template(
            &expanded_text,
            &self.prompt_templates(),
        );
        self._queue_follow_up(&expanded_text, images).await;
        Ok(())
    }

    /// Run extension `input` handlers for a queued steer/follow-up message.
    /// Returns `Ok(None)` when an extension handled the input (do not queue).
    async fn dispatch_queued_input(
        &self,
        text: &str,
        images: Option<Vec<ContentBlock>>,
    ) -> Result<Option<(String, Option<Vec<ContentBlock>>)>, String> {
        let Some(registry) = &self.extension_registry else {
            return Ok(Some((text.to_string(), images)));
        };
        match crate::core::extensions::dispatcher::dispatch_input(
            crate::core::extensions::dispatcher::DispatchInputParams {
                registry,
                text,
                source: "interactive",
                images: images.as_deref(),
                streaming_behavior: None,
                ext_ctx: &self.ext_ctx,
            },
        )
        .await
        {
            crate::core::extensions::dispatcher::InputEventResult::Handled => Ok(None),
            crate::core::extensions::dispatcher::InputEventResult::Continue { text, images } => {
                Ok(Some((text, images)))
            }
        }
    }

    /// Internal: enqueue an already-expanded steering message (matching TS
    /// `_queueSteer`, which receives pre-expanded text and skips the extension
    /// command check — the caller has already handled commands).
    async fn _queue_steer(&self, text: &str, images: Option<Vec<ContentBlock>>) {
        let timestamp = chrono::Utc::now().timestamp_millis();
        let mut content = vec![ContentBlock::text(text)];
        if let Some(imgs) = images {
            content.extend(imgs);
        }
        let message = AgentMessage::User { content, timestamp };
        // 入队先拿 id，再镜像：镜像与队列的顺序/ id 始终一致。
        // （镜像供 pendingMessageCount / getSteeringMessages / QueueUpdate
        // 事件使用，对齐 TS _queueSteer 推入 `_steeringMessages` 并发队列更新。）
        let id = self.agent.steer(message).await;
        self.steering_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PendingQueueItem {
                id,
                text: text.to_string(),
            });
        self._emit_queue_update();
    }

    /// Internal: enqueue an already-expanded follow-up message (matching TS
    /// `_queueFollowUp`).
    async fn _queue_follow_up(&self, text: &str, images: Option<Vec<ContentBlock>>) {
        let timestamp = chrono::Utc::now().timestamp_millis();
        let mut content = vec![ContentBlock::text(text)];
        if let Some(imgs) = images {
            content.extend(imgs);
        }
        let message = AgentMessage::User { content, timestamp };
        let id = self.agent.follow_up(message).await;
        self.follow_up_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PendingQueueItem {
                id,
                text: text.to_string(),
            });
        self._emit_queue_update();
    }

    /// Throw if the text is an extension command (cannot be queued), matching
    /// TS `_throwIfExtensionCommand`.
    fn _throw_if_extension_command(&self, text: &str) -> Result<(), String> {
        if !text.starts_with('/') {
            return Ok(());
        }
        let space_idx = text.find(' ');
        let command_name = if let Some(idx) = space_idx {
            &text[1..idx]
        } else {
            &text[1..]
        };
        if let Some(ref registry) = self.extension_registry {
            let commands = registry.commands();
            if commands.iter().any(|c| c.name == command_name) {
                return Err(format!(
                    "Extension command \"/{command_name}\" cannot be queued. Use prompt() or execute the command when not streaming."
                ));
            }
        }
        Ok(())
    }

    /// Check if there are queued messages, matching original hasQueuedMessages().
    pub async fn has_queued_messages(&self) -> bool {
        self.agent.has_queued_messages().await
    }

    /// Clear all queued messages, matching original clearAllQueues().
    /// Returns the cleared messages, matching TS clearQueue().
    pub async fn clear_all_queues(&self) -> (Vec<String>, Vec<String>) {
        let (steering, follow_up) = self.clear_all_queue_items().await;
        (
            steering.into_iter().map(|item| item.text).collect(),
            follow_up.into_iter().map(|item| item.text).collect(),
        )
    }

    /// 清空两个队列并返回被清出的项（带稳定 id）。
    ///
    /// Stop 后回填草稿的宿主可以用它把被撤回的输入连同 id 一起取回；
    /// 旧的 [`Self::clear_all_queues`] 只是它的纯文本投影。
    pub async fn clear_all_queue_items(&self) -> (Vec<PendingQueueItem>, Vec<PendingQueueItem>) {
        let steering = self
            .steering_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect::<Vec<_>>();
        let follow_up = self
            .follow_up_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect::<Vec<_>>();
        self.agent.clear_all_queues().await;
        self._emit_queue_update();
        (steering, follow_up)
    }

    /// 按 id 撤回一条待发送的 steering 消息，返回被撤回的队列项。
    ///
    /// 队列项不存在（已发送/已被撤回/ id 不属 steering）时返回 `None`。
    /// 可在 run 进行中调用（不经过 agent 的 tool/run 锁）。
    pub async fn withdraw_steering(&self, id: &str) -> Option<PendingQueueItem> {
        let message = self.agent.withdraw_steering(id).await?;
        let item = self.take_mirror_item(id, &self.steering_messages, &message);
        self._emit_queue_update();
        Some(item)
    }

    /// 按 id 撤回一条待发送的 follow-up 消息。
    pub async fn withdraw_follow_up(&self, id: &str) -> Option<PendingQueueItem> {
        let message = self.agent.withdraw_follow_up(id).await?;
        let item = self.take_mirror_item(id, &self.follow_up_messages, &message);
        self._emit_queue_update();
        Some(item)
    }

    /// 按 id 撤回任意队列里的待发送消息（id 自带队列前缀，见
    /// [`PendingQueueItem`]）。
    pub async fn withdraw_queued(&self, id: &str) -> Option<PendingQueueItem> {
        let withdrawn = self.agent.withdraw_queued(id).await?;
        let mirror = match withdrawn.kind {
            pi_agent_core::types::QueueKind::Steering => &self.steering_messages,
            pi_agent_core::types::QueueKind::FollowUp => &self.follow_up_messages,
        };
        let item = self.take_mirror_item(id, mirror, &withdrawn.message);
        self._emit_queue_update();
        Some(item)
    }

    /// 从镜像里移除已撤回的项；镜像里没有（扩展直接入队、未经镜像）时用
    /// 消息文本重建一个返回值。
    fn take_mirror_item(
        &self,
        id: &str,
        mirror: &Arc<std::sync::Mutex<Vec<PendingQueueItem>>>,
        message: &AgentMessage,
    ) -> PendingQueueItem {
        let mut mirror = mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match mirror.iter().position(|item| item.id == id) {
            Some(index) => mirror.remove(index),
            None => PendingQueueItem {
                id: id.to_string(),
                text: agent_message_text(message),
            },
        }
    }

    /// Lock-free queue mirror handles for the interactive TUI: the command
    /// task holds the session mutex for the whole run, so keypress-time
    /// queueing (TS synchronous isStreaming check → `_queueSteer`/
    /// `_queueFollowUp`) must bypass it. The handles share the same Arcs as
    /// the session mirrors, keeping consumption matching and QueueUpdate
    /// events accurate.
    pub fn queue_mirror_handles(&self) -> (QueueMirrorHandle, QueueMirrorHandle) {
        (
            self.steering_messages.clone(),
            self.follow_up_messages.clone(),
        )
    }

    /// Retry the last turn, matching the retry path of the original.
    /// Returns the new messages on success.
    ///
    /// A failed/aborted run leaves its failure assistant message as the last
    /// entry of `agent.state.messages`; `Agent::continue_run()` rejects a
    /// transcript ending on an assistant message ("Cannot continue from
    /// message role: assistant"). TS performs the same cleanup before
    /// continuing: `_prepareRetry` → `_omitRecoveryAttempt` (omits the failed
    /// attempt from the projection) → `_refreshFinalizedContext` (replaces
    /// `agent.state.messages` with that projection) → `agent.continue()`
    /// (`agent-session.ts` v0.87.1).
    pub async fn retry(
        &self,
    ) -> Result<Vec<AgentMessage>, Box<dyn std::error::Error + Send + Sync>> {
        self.drop_failed_assistant_from_state().await;
        self.agent.continue_run().await
    }

    /// Drop a trailing failed/aborted assistant message from agent state
    /// (kept in the session file for history), mirroring TS
    /// `_omitRecoveryAttempt` / `_prepareRetry`. A completed assistant message
    /// is left alone so `continue_run()` still refuses to continue past a
    /// finished answer. Returns whether a message was dropped.
    async fn drop_failed_assistant_from_state(&self) -> bool {
        let mut msgs = self.agent.messages().await;
        let failed = matches!(
            msgs.last(),
            Some(AgentMessage::Assistant {
                stop_reason: Some(
                    pi_agent_core::pi_ai_types::StopReason::Error
                        | pi_agent_core::pi_ai_types::StopReason::Aborted
                ),
                ..
            })
        );
        if !failed {
            return false;
        }
        msgs.pop();
        self.agent.set_initial_messages(msgs).await;
        true
    }

    /// Abort in-progress retry, matching TS abortRetry().
    pub fn abort_retry(&self) {
        // Abort the retry backoff, matching TS abortRetry() which calls `this._retryAbortController?.abort()`.
        if let Some(sender) = self
            .retry_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
        // Reset retry state
        *self
            .retry_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
    }

    /// Cancel in-progress compaction (manual or auto), matching TS abortCompaction().
    pub fn abort_compaction(&self) {
        self.compaction_abort_handle().abort();
    }

    /// Lock-free abort handle for the TUI: compaction runs while the command
    /// task holds the session mutex, so an abort routed through the command
    /// channel would queue behind the lock; the handle touches only sync
    /// mutexes and can cancel immediately.
    pub fn compaction_abort_handle(&self) -> CompactionAbortHandle {
        CompactionAbortHandle {
            compaction: self.compaction_abort.clone(),
            auto_compaction: self.auto_compaction_abort.clone(),
        }
    }

    /// Lock-free retry-abort handle for the TUI (see [`RetryAbortHandle`]).
    /// Aborting makes `_prepare_retry`'s watch branch fire
    /// `AutoRetryEnd(success=false)`, which clears the countdown and
    /// surfaces "Retry cancelled" (TS parity).
    pub fn retry_abort_handle(&self) -> RetryAbortHandle {
        RetryAbortHandle {
            retry: self.retry_abort.clone(),
        }
    }

    /// Cancel in-progress branch summarization, matching TS abortBranchSummary().
    pub fn abort_branch_summary(&self) {
        if let Some(sender) = self
            .branch_summary_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
    }

    // =========================================================================
    // Export
    // =========================================================================

    /// Export the session as HTML, matching the original exportHTML().
    /// Returns the HTML content as a string.
    // =========================================================================
    // Event Subscription (Session-level)
    // =========================================================================

    /// Emit an event to all registered session event listeners.
    #[allow(clippy::empty_line_after_doc_comments)]
    /// Retry policy + callbacks shared by compaction and branch-summary
    /// summarization calls (match TS `_summarizationRetryCallbacks`). Uses the
    /// same `settings.retry` budget/backoff as agent-turn retries so a single
    /// transient stream drop no longer fails the whole operation.
    fn _summarization_retry_callbacks(
        &self,
        source: &str,
        reason: Option<String>,
    ) -> pi_agent_core::pi_ai_types::RetryCallbacks {
        let listeners = self.event_listeners.clone();
        let source = source.to_string();
        let reason = reason.clone();
        let listeners_scheduled = listeners.clone();
        let listeners_attempt = listeners.clone();
        let listeners_finished = listeners;
        pi_agent_core::pi_ai_types::RetryCallbacks {
            on_retry_scheduled: Some(Arc::new(
                move |attempt, max_attempts, delay_ms, error_message| {
                    let evt = AgentSessionEvent::SummarizationRetryScheduled {
                        attempt,
                        max_attempts,
                        delay_ms,
                        error_message,
                    };
                    let batch = {
                        let l = listeners_scheduled
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        l.iter().cloned().collect::<Vec<_>>()
                    };
                    notify_session_listeners(batch, evt);
                },
            )),
            on_retry_attempt_start: Some(Arc::new(move || {
                let evt = AgentSessionEvent::SummarizationRetryAttemptStart {
                    source: source.clone(),
                    reason: reason.clone(),
                };
                let batch = {
                    let l = listeners_attempt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    l.iter().cloned().collect::<Vec<_>>()
                };
                notify_session_listeners(batch, evt);
            })),
            on_retry_finished: Some(Arc::new(move |_, _, _| {
                let evt = AgentSessionEvent::SummarizationRetryFinished {};
                let batch = {
                    let l = listeners_finished
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    l.iter().cloned().collect::<Vec<_>>()
                };
                notify_session_listeners(batch, evt);
            })),
        }
    }

    fn _emit(&self, event: AgentSessionEvent) {
        emit_session_event(&self.event_listeners, event);
    }

    /// Append a custom message to the session and publish its events
    /// (TS `_appendCustomMessage`).
    async fn _append_custom_message(&self, message: AgentMessage) {
        append_custom_message(
            &self.session_manager,
            &self.event_listeners,
            &self.agent,
            message,
        )
        .await;
    }

    /// Append the custom messages queued while the agent was running
    /// (TS `_flushPendingCustomMessages`).
    async fn _flush_pending_custom_messages(&self) {
        flush_pending_custom_messages(
            &self.pending_custom_messages,
            &self.session_manager,
            &self.event_listeners,
            &self.agent,
        )
        .await;
    }

    /// Messages handed to boundary handlers as pending context: queued steering
    /// or follow-up messages plus custom messages awaiting a safe boundary
    /// (TS `_getPendingBoundaryMessages`).
    async fn _get_pending_boundary_messages(&self) -> Vec<serde_json::Value> {
        let mut messages = self.agent.peek_queued_messages().await;
        messages.extend(
            self.pending_custom_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null))
            .collect()
    }

    /// Emit a queue_update event with current steering and follow-up messages.
    fn _emit_queue_update(&self) {
        let steering = self
            .steering_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let follow_up = self
            .follow_up_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self._emit(queue_update_event(&steering, &follow_up));
    }

    /// Dispatch the `agent_before_settle` boundary (TS `_runBeforeSettleBoundary`).
    /// Commits returned session-entry drafts and returns whether one more
    /// provider request was requested and the context can continue.
    async fn dispatch_before_settle_boundary(&self) -> bool {
        use pi_extension_api::{
            AgentActivityOutcome, BoundaryContextPreview, BoundaryKind, BoundaryState,
        };
        let Some(registry) = &self.extension_registry else {
            return false;
        };
        let hr = registry.hook_runner();
        if !hr.has_boundary_handlers(BoundaryKind::AgentBeforeSettle) {
            return false;
        }
        let outcome = {
            let messages = self.agent.messages().await;
            match messages.iter().rev().find_map(|m| match m {
                pi_agent_core::types::AgentMessage::Assistant { stop_reason, .. } => {
                    Some(stop_reason.clone())
                }
                _ => None,
            }) {
                Some(Some(pi_agent_core::pi_ai_types::StopReason::Aborted)) => {
                    AgentActivityOutcome::Aborted
                }
                Some(Some(pi_agent_core::pi_ai_types::StopReason::Error)) => {
                    AgentActivityOutcome::Error
                }
                _ => AgentActivityOutcome::Completed,
            }
        };
        let pending = self._get_pending_boundary_messages().await;
        let has_queued = self.agent.has_queued_messages().await;
        let pending_custom_context = !self
            .pending_custom_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let build = |drafts: &[pi_extension_api::SessionBoundaryDraft]| {
            let sm = self.get_session_manager();
            build_boundary_preview(
                &sm,
                drafts,
                pending.clone(),
                BoundaryKind::AgentBeforeSettle,
                has_queued,
                pending_custom_context,
            )
        };
        let initial = build(&[]).unwrap_or(BoundaryContextPreview {
            context_entries: Vec::new(),
            context_messages: Vec::new(),
            llm_messages: Vec::new(),
            pending_messages: Vec::new(),
            can_continue: false,
        });
        let state = BoundaryState {
            entries: Vec::new(),
            continue_: false,
            context: initial,
            outcome,
        };
        let result = hr
            .run_boundary(BoundaryKind::AgentBeforeSettle, state, build)
            .await;
        if result.valid && !result.entries.is_empty() {
            {
                let mut mgr = self.get_session_manager();
                let _ = apply_boundary_drafts(&mut mgr, &result.entries);
            }
            self.refresh_context().await;
        }
        // TS `_runBeforeSettleBoundary` flushes the deferred custom messages
        // right after committing the drafts, before the final context check.
        self._flush_pending_custom_messages().await;
        // TS `_runBeforeSettleBoundary`: queued messages alone also ask for one
        // more turn, and either way the committed context must be runnable.
        let should_continue = result.valid && (result.continue_ || has_queued);
        if !should_continue {
            return false;
        }
        let can_continue = build(&[]).map(|p| p.can_continue).unwrap_or(false);
        if !can_continue {
            if result.continue_ {
                report_invalid_boundary_continuation(
                    &self.extension_error_listener,
                    "agent_before_settle",
                );
            }
            return false;
        }
        true
    }

    /// Emit agent_settled and resolve idle waiters (TS `_emitAgentSettled`).
    ///
    /// Extensions see the event first, then session listeners; runs requested
    /// while handlers are running are deferred until every handler finished, so
    /// a handler never observes a reentrant `agent_start`.
    async fn _emit_agent_settled(&self) {
        // TS `_emitAgentSettled` notifies the warmer before clearing the active
        // flag: in `streaming` mode settling is what stops warming.
        if let Some(warmer) = &self.cache_warmer {
            warmer.lock().await.on_agent_settled();
        }
        *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        *self
            .is_emitting_agent_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        // Fire agent_settled to extensions（携带 ctx，扩展可在空闲边界发送
        // 自动延续消息）。
        if let Some(ref registry) = self.extension_registry {
            registry
                .hook_runner()
                .fire_agent_settled(Some(&self.ext_ctx))
                .await;
        }
        self._emit(AgentSessionEvent::AgentSettled);
        *self
            .is_emitting_agent_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.run_deferred_settled_actions().await;
    }

    /// Replay the runs requested from `agent_settled` handlers, then resolve
    /// idle waiters (TS `_emitAgentSettled`'s deferred drain).
    async fn run_deferred_settled_actions(&self) {
        let actions = {
            let mut queue = self
                .deferred_settled_actions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *queue)
        };
        for action in actions {
            match action {
                DeferredSettledAction::Prompt { text, options } => {
                    // Boxed: replaying a prompt re-enters the settle loop, so the
                    // call graph is recursive.
                    let _ = Box::pin(self.prompt(&text, options)).await;
                }
                DeferredSettledAction::CustomTurn {
                    custom_type,
                    message,
                } => {
                    self.get_session_manager().append_custom_message_entry(
                        &custom_type,
                        serde_json::to_value(&message).unwrap_or_default(),
                        true,
                        None,
                    );
                    self.agent.process(vec![message]).await.ok();
                }
            }
        }
        self.idle_notify.notify_waiters();
    }

    /// Check whether the agent should retry after an agent_end event.
    /// Matches TS `_willRetryAfterAgentEnd`: retry must be enabled and under
    /// the attempt cap, and the last assistant message (searched from the end)
    /// must be a retryable error.
    fn _will_retry_after_agent_end(&self, event: &AgentEvent) -> bool {
        if let AgentEvent::AgentEnd { messages } = event {
            let retry_settings = self
                .settings_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_retry_settings();
            let retry_attempt = *self
                .retry_attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // TS passes this.model?.contextWindow ?? 0; a synchronous method
            // cannot await agent state, so overflow detection falls back to
            // error-message patterns only (context_window 0 disables the
            // usage-based cases, matching TS when no context window is known).
            return will_retry_after_agent_end(messages, retry_attempt, &retry_settings, 0);
        }
        false
    }

    /// Check if an error message is retryable (transient provider/transport error).
    /// Matches TS isRetryableAssistantError() logic.
    fn _is_retryable_error_message(&self, error_message: &str) -> bool {
        is_retryable_error_message(error_message)
    }

    /// Subscribe to session-level events (AgentSessionEvent).
    /// Returns an unsubscribe handle. Call `handle.unsubscribe()` to stop receiving events.
    /// Matches TS `subscribe()` which returns AgentSessionEvent.
    pub fn subscribe_session_events(
        &self,
        listener: AgentSessionEventListener,
    ) -> SessionEventUnsubscribeHandle {
        let mut listeners = self
            .event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = listeners.subscribe(listener);
        SessionEventUnsubscribeHandle {
            listeners: self.event_listeners.clone(),
            id,
        }
    }

    pub fn export_html(&self) -> String {
        let mgr = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        render_session_html(&mgr)
    }
    /// Export the session as HTML to a file, matching the original exportHTMLToFile().
    /// Returns the file path on success.
    pub fn export_html_to_file(&self, file_path: Option<&str>) -> Result<String, String> {
        let html = self.export_html();
        let path = file_path.map(|p| p.to_string()).unwrap_or_else(|| {
            let mgr = self
                .session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let session_id = mgr.get_session_id();
            format!("session_{}.html", session_id)
        });
        std::fs::write(&path, &html).map_err(|e| format!("Failed to write HTML file: {}", e))?;
        Ok(path)
    }

    /// Export the current session branch to a JSONL file, matching TS exportToJsonl().
    /// Writes the session header followed by all entries on the current branch path.
    pub fn export_to_jsonl(&self, output_path: Option<&str>) -> Result<String, String> {
        use crate::core::session_manager::CURRENT_SESSION_VERSION;
        use crate::utils::paths::{resolve_path, PathOptions};
        let mgr = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cwd = mgr.get_cwd().to_string();
        let raw_path = output_path.map(|p| p.to_string()).unwrap_or_else(|| {
            let ts = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S");
            format!("session-{}.jsonl", ts)
        });
        let file_path = resolve_path(&raw_path, &cwd, &PathOptions::default());

        let dir = std::path::Path::new(&file_path)
            .parent()
            .ok_or_else(|| format!("Invalid output path: {file_path} has no parent directory"))?;
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }

        let header = serde_json::json!({
            "type": "session",
            "version": CURRENT_SESSION_VERSION,
            "id": mgr.get_session_id(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "cwd": mgr.get_cwd(),
        });

        let branch_entries = mgr.get_branch(None);
        let mut lines = vec![serde_json::to_string(&header).map_err(|e| e.to_string())?];

        // Re-chain parentIds to form a linear sequence
        let mut prev_id: Option<String> = None;
        for entry in &branch_entries {
            let mut linear = serde_json::to_value(entry).map_err(|e| e.to_string())?;
            if let Some(obj) = linear.as_object_mut() {
                if let Some(prev) = &prev_id {
                    obj.insert(
                        "parentId".to_string(),
                        serde_json::Value::String(prev.clone()),
                    );
                } else {
                    obj.insert("parentId".to_string(), serde_json::Value::Null);
                }
            }
            lines.push(serde_json::to_string(&linear).map_err(|e| e.to_string())?);
            prev_id = Some(entry.id().to_string());
        }

        std::fs::write(
            &file_path,
            lines.join(
                "
",
            ) + "
",
        )
        .map_err(|e| e.to_string())?;
        Ok(file_path)
    }

    /// Get all user messages from session for fork selector, matching TS getUserMessagesForForking().
    pub fn get_user_messages_for_forking(&self) -> Vec<(String, String)> {
        let mgr = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = mgr.get_entries();
        let mut result = Vec::new();

        for entry in &entries {
            if let SessionEntry::Message { message, .. } = entry {
                if let Some(role) = message.get("role").and_then(|v| v.as_str()) {
                    if role == "user" {
                        // Extract text from string or content-block array
                        // (matching TS contentText()).
                        let text = message_content_text(message);
                        if !text.is_empty() {
                            result.push((entry.id().to_string(), text));
                        }
                    }
                }
            }
        }

        result
    }
}
/// Render a session as standalone HTML, matching the original
/// `exportHTMLToFile` output. Used by `AgentSession::export_html` and the CLI
/// `--export <session-file>` command.
pub fn render_session_html(mgr: &crate::core::session_manager::SessionManager) -> String {
    let entries = mgr.get_entries();
    let session_name = mgr
        .get_session_name()
        .unwrap_or_else(|| "Session".to_string());
    let session_id = mgr.get_session_id();
    let cwd = mgr.get_cwd();

    let mut html = String::new();
    html.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n");
    html.push_str("<meta charset=\"UTF-8\">\n");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n");
    html.push_str(&format!("<title>{}</title>\n", html_escape(&session_name)));
    html.push_str("<style>\n");
    html.push_str("body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; max-width: 800px; margin: 0 auto; padding: 20px; background: #fff; color: #333; }\n");
    html.push_str(".message { margin: 12px 0; padding: 12px; border-radius: 8px; }\n");
    html.push_str(".message.user { background: #f0f7ff; border-left: 3px solid #4a90d9; }\n");
    html.push_str(".message.assistant { background: #f5f5f5; border-left: 3px solid #6b7280; }\n");
    html.push_str(".message.tool { background: #faf5ff; border-left: 3px solid #a855f7; font-family: monospace; font-size: 13px; }\n");
    html.push_str(".message.error { background: #fef2f2; border-left: 3px solid #ef4444; }\n");
    html.push_str(".message .role { font-weight: 600; font-size: 12px; text-transform: uppercase; color: #666; margin-bottom: 4px; }\n");
    html.push_str(".message .content { white-space: pre-wrap; word-break: break-word; }\n");
    html.push_str(".message .timestamp { font-size: 11px; color: #999; margin-top: 4px; }\n");
    html.push_str(".header { text-align: center; margin-bottom: 24px; padding-bottom: 16px; border-bottom: 1px solid #e5e7eb; }\n");
    html.push_str(".header h1 { font-size: 20px; margin: 0; }\n");
    html.push_str(".header .meta { font-size: 12px; color: #666; margin-top: 4px; }\n");
    html.push_str("</style>\n</head>\n<body>\n");

    // Header
    html.push_str("<div class=\"header\">\n");
    html.push_str(&format!("<h1>{}</h1>\n", html_escape(&session_name)));
    html.push_str(&format!(
        "<div class=\"meta\">Session: {} | CWD: {}</div>\n",
        html_escape(session_id),
        html_escape(cwd)
    ));
    html.push_str("</div>\n");

    // Messages
    for entry in entries {
        match entry {
            crate::core::session_manager::SessionEntry::Message {
                message, timestamp, ..
            } => {
                let role = message
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let content = message
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let css_class = match role {
                    "user" => "user",
                    "assistant" => "assistant",
                    "toolResult" | "tool_result" => "tool",
                    _ => "",
                };
                html.push_str(&format!("<div class=\"message {}\">\n", css_class));
                html.push_str(&format!(
                    "<div class=\"role\">{}</div>\n",
                    html_escape(role)
                ));
                html.push_str(&format!(
                    "<div class=\"content\">{}</div>\n",
                    html_escape(content)
                ));
                html.push_str(&format!(
                    "<div class=\"timestamp\">{}</div>\n",
                    html_escape(timestamp)
                ));
                html.push_str("</div>\n");
            }
            crate::core::session_manager::SessionEntry::Compaction {
                summary, timestamp, ..
            } => {
                html.push_str("<div class=\"message\" style=\"background: #fffbeb; border-left: 3px solid #f59e0b;\">\n");
                html.push_str("<div class=\"role\">Compaction</div>\n");
                html.push_str(&format!(
                    "<div class=\"content\">{}</div>\n",
                    html_escape(summary)
                ));
                html.push_str(&format!(
                    "<div class=\"timestamp\">{}</div>\n",
                    html_escape(timestamp)
                ));
                html.push_str("</div>\n");
            }
            crate::core::session_manager::SessionEntry::BranchSummary {
                summary,
                timestamp,
                ..
            } => {
                html.push_str("<div class=\"message\" style=\"background: #f0fdf4; border-left: 3px solid #22c55e;\">\n");
                html.push_str("<div class=\"role\">Branch Summary</div>\n");
                html.push_str(&format!(
                    "<div class=\"content\">{}</div>\n",
                    html_escape(summary)
                ));
                html.push_str(&format!(
                    "<div class=\"timestamp\">{}</div>\n",
                    html_escape(timestamp)
                ));
                html.push_str("</div>\n");
            }
            _ => {}
        }
    }

    html.push_str("</body>\n</html>\n");
    html
}

/// Extract plain text from a message's `content` field, which may be a
/// string or an array of content blocks (matching TS `contentText`).
fn message_content_text(message: &serde_json::Value) -> String {
    match message.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                    b.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<&str>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Escape HTML special characters.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Consume a stream_fn event stream into a final `AssistantMessage`.
/// Errors and premature stream endings are normalized to an error message so
/// the retry loop can classify them (match TS `streamFn(...).result()`).
async fn consume_stream_to_message(
    stream_fn: pi_agent_core::types::StreamFn,
    model: pi_agent_core::pi_ai_types::Model,
    context: pi_agent_core::pi_ai_types::Context,
    fn_options: pi_agent_core::types::StreamFnOptions,
) -> pi_agent_core::pi_ai_types::AssistantMessage {
    let error_message = |e: String| pi_agent_core::pi_ai_types::AssistantMessage {
        provider_thinking_level: None,
        content: vec![],
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pi_agent_core::pi_ai_types::Usage::default(),
        stop_reason: pi_agent_core::pi_ai_types::StopReason::Error,
        error_message: Some(e),
        raw_stop_reason: None,
        end_turn: None,
        timestamp: chrono::Utc::now().timestamp_millis(),

        deferred: None,
    };

    match stream_fn(model.clone(), context, None, fn_options).await {
        Ok(mut stream) => {
            use futures::StreamExt;
            let mut last_message: Option<pi_agent_core::pi_ai_types::AssistantMessage> = None;
            while let Some(event) = stream.next().await {
                if let pi_agent_core::pi_ai_types::AssistantMessageEvent::Done { message, .. } =
                    &event
                {
                    last_message = Some(message.clone());
                    break;
                }
            }
            last_message.unwrap_or_else(|| {
                error_message("Stream ended without a terminal event".to_string())
            })
        }
        Err(e) => error_message(e.to_string()),
    }
}

impl AgentSession {
    // =========================================================================
    // Extension Message Handling
    // =========================================================================

    /// Send a user message (for extensions), matching original sendUserMessage().
    /// Send a user message, matching TS sendUserMessage().
    /// Supports `deliverAs` option for streaming behavior.
    ///
    /// Propagates `prompt()` errors (no model / no API key) so extension
    /// callers can surface them, matching TS `sendUserMessage()` which lets
    /// `prompt()` throw and the caller catches it.
    pub async fn send_user_message(
        &self,
        content: &str,
        options: Option<SendUserMessageOptions>,
    ) -> Result<(), String> {
        let opts = options.unwrap_or_default();
        self.prompt(
            content,
            Some(PromptOptions {
                expand_prompt_templates: Some(false),
                images: None,
                streaming_behavior: opts.deliver_as,
                source: Some("extension".to_string()),
                preflight_result: None,
            }),
        )
        .await
    }

    // =========================================================================
    // Lifecycle
    // =========================================================================

    /// Invalidate the extension context, marking it as stale.
    /// Called by AgentSessionRuntime during session replacement.
    pub fn invalidate_ext_ctx(&self) {
        // self.ext_ctx.invalidate() removed — ExtensionContext no longer has this method
    }

    /// Execute a bash command directly, matching the original executeBash().
    /// Returns the command output as a string.
    /// Execute a bash command, matching TS executeBash().
    /// Supports abort via bash_abort controller and optional on_chunk callback.
    pub async fn execute_bash(
        &self,
        command: &str,
        on_chunk: Option<ChunkCallback>,
        exclude_from_context: Option<bool>,
        id: Option<String>,
    ) -> Result<crate::core::bash_executor::BashExecutorResult, String> {
        use crate::core::bash_executor::{BashExecutor, BashExecutorOptions};

        // Dispatch user_bash event to extensions. A handler that returns a
        // result fails closed: invalid or unsupported results abort without
        // falling back to local execution (TS 509ee2bd0). `None` continues
        // propagation to local execution.
        if let Some(ref registry) = self.extension_registry {
            if let Some(result) = crate::core::extensions::dispatcher::dispatch_user_bash(
                registry,
                command,
                &self.cwd,
                &self.ext_ctx,
            )
            .await
            {
                return interpret_user_bash_result(result);
            }
        }

        // Create abort signal, matching TS `this._bashAbortController = new AbortController()`
        let (tx, rx) = tokio::sync::watch::channel(false);
        *self
            .bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);

        let executor = BashExecutor::new(&self.cwd);
        // Apply the configured shell path and command prefix (matching TS
        // executeBash() which reads settingsManager.getShellPath() and
        // getShellCommandPrefix()).
        let (shell_path, command_prefix) = {
            let sm = self
                .settings_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                sm.get_shell_path().map(|s| s.to_string()),
                sm.get_shell_command_prefix().map(|s| s.to_string()),
            )
        };
        // Forward output deltas to the caller AND emit bash_execution_update
        // events (match TS #6971).
        let event_listeners = self.event_listeners.clone();
        let on_chunk = {
            let on_chunk = on_chunk;
            let id = id.clone();
            Box::new(move |delta: &str| {
                if let Some(cb) = &on_chunk {
                    cb(delta);
                }
                let evt = AgentSessionEvent::BashExecutionUpdate {
                    id: id.clone(),
                    delta: delta.to_string(),
                };
                let batch = {
                    let l = event_listeners
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    l.iter().cloned().collect::<Vec<_>>()
                };
                notify_session_listeners(batch, evt);
            })
        };
        let options = BashExecutorOptions {
            on_chunk: Some(on_chunk),
            signal: Some(rx),
            shell_path,
            command_prefix,
        };

        let result = executor
            .execute(command, Some(options))
            .await
            .map_err(|e| e.to_string())?;

        // Clear abort controller, matching TS `this._bashAbortController = undefined`
        *self
            .bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        // Record bash result in session history, matching TS recordBashResult()
        self.record_bash_result(
            command,
            &result.output,
            result.exit_code,
            result.cancelled,
            result.truncated,
            result.full_output_path.clone(),
            exclude_from_context,
        )
        .await;

        Ok(result)
    }

    /// Whether a bash command is currently running, matching TS `get isBashRunning()`.
    pub fn is_bash_running(&self) -> bool {
        self.bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Record a bash execution result, matching TS `recordBashResult()`.
    /// Queues the result when the agent is streaming; appends immediately otherwise.
    pub async fn record_bash_result(
        &self,
        command: &str,
        output: &str,
        exit_code: Option<i32>,
        cancelled: bool,
        truncated: bool,
        full_output_path: Option<String>,
        exclude_from_context: Option<bool>,
    ) {
        use pi_agent_core::types::AgentMessage;

        let bash_message = AgentMessage::BashExecution {
            command: command.to_string(),
            output: output.to_string(),
            exit_code,
            cancelled,
            truncated,
            full_output_path,
            timestamp: chrono::Utc::now().timestamp_millis(),
            exclude_from_context,
        };

        // If agent is streaming, queue for later (matching TS _pendingBashMessages)
        if *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            let value = serde_json::to_value(&bash_message).unwrap_or_default();
            self.pending_bash_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(value);
        } else {
            // Not streaming: persist to the session and refresh the finalized
            // context (matching TS `recordBashResult` → `appendMessage` +
            // `_refreshFinalizedContext`).
            let value = serde_json::to_value(&bash_message).unwrap_or_default();
            self.get_session_manager().append_message(value);
            self.refresh_context().await;
        }
    }

    /// Rebuild the agent's message context from the canonical session projection
    /// (TS `_refreshFinalizedContext`). Extension/session-side context edits take
    /// effect after this call.
    pub async fn refresh_context(&self) {
        let messages = {
            self.get_session_manager()
                .build_projected_context_messages()
        };
        self.agent.set_initial_messages(messages).await;
    }

    /// Whether there are pending bash messages waiting to be flushed,
    /// matching TS `get hasPendingBashMessages()`.
    pub fn has_pending_bash_messages(&self) -> bool {
        !self
            .pending_bash_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Abort running bash command, matching TS `abortBash()`.
    pub fn abort_bash(&self) {
        if let Some(sender) = self
            .bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(true);
        }
    }

    /// Abort the current operation and wait for the agent to become idle,
    /// matching TS `abort()` which calls abortRetry() + agent.abort() +
    /// waitForIdle().
    /// Mark the current run as abort-requested without waiting for it to
    /// settle. Callers that spawn `abort()` in the background must call this
    /// synchronously first, otherwise the flag could be set after the next
    /// run has already started (v0.87.1 sets `_agentRunAbortRequested` at
    /// request time).
    pub fn request_abort(&self) {
        if *self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            self.agent_run_abort_requested
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub async fn abort(&self) {
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        self.agent.abort().await;
        self.wait_for_idle().await;
    }

    /// Wait for the agent to finish processing (idle).
    pub async fn wait_for_idle(&self) {
        if !*self
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return;
        }
        self.idle_notify.notified().await;
    }

    /// Set steering message mode, matching TS setSteeringMode().
    /// Saves to settings and updates the agent's queue mode.
    pub async fn set_steering_mode(&self, mode: QueueMode) {
        self.agent.set_steering_mode(mode).await;
        if let Ok(mut sm) = self.settings_manager.lock() {
            let mode_str = match mode {
                QueueMode::All => "all",
                QueueMode::OneAtATime => "one-at-a-time",
            };
            let mode = if mode_str == "all" {
                crate::core::settings_manager::SteeringMode::All
            } else {
                crate::core::settings_manager::SteeringMode::OneAtATime
            };
            sm.set_steering_mode(mode);
        }
    }

    /// Set follow-up message mode, matching TS setFollowUpMode().
    /// Saves to settings and updates the agent's queue mode.
    pub async fn set_follow_up_mode(&self, mode: QueueMode) {
        self.agent.set_follow_up_mode(mode).await;
        if let Ok(mut sm) = self.settings_manager.lock() {
            let mode_str = match mode {
                QueueMode::All => "all",
                QueueMode::OneAtATime => "one-at-a-time",
            };
            let mode = if mode_str == "all" {
                crate::core::settings_manager::FollowUpMode::All
            } else {
                crate::core::settings_manager::FollowUpMode::OneAtATime
            };
            sm.set_follow_up_mode(mode);
        }
    }

    /// Set auto-compaction enabled, matching TS setAutoCompactionEnabled().
    /// Persists the preference and updates the runtime compaction settings that
    /// the trigger check (`check_auto_compact` -> `should_compact`) actually
    /// reads, so the toggle takes effect immediately.
    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.set_compaction_enabled(enabled);
        }
        if let Ok(mut s) = self.compaction_settings.lock() {
            s.compact_on_threshold = enabled;
        }
    }

    /// Whether auto-compaction is enabled, matching TS `get autoCompactionEnabled()`.
    pub fn auto_compaction_enabled(&self) -> bool {
        self.compaction_settings
            .lock()
            .map(|s| s.compact_on_threshold)
            .unwrap_or(true)
    }

    /// Get a reference to the loaded resources (skills, prompt templates, context files),
    /// matching TS `get resourceLoader()`. Returns an owned snapshot so callers
    /// never hold the internal lock across await points.
    pub fn resource_loader(&self) -> Option<LoadedResources> {
        self.resource_loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|loader| loader.get_resources().clone())
    }

    /// Reload session state and discover resources from disk, matching TS reload().
    pub async fn reload(&self) {
        // TS `reload()` remembers the previous `defaultTools` selection before
        // reloading settings so tools newly added to it can be activated below.
        let previous_default_tools: std::collections::HashSet<String> = if self.uses_default_tools {
            self.settings_manager
                .lock()
                .map(|sm| sm.resolved_default_tools())
                .unwrap_or_default()
                .into_iter()
                .collect()
        } else {
            std::collections::HashSet::new()
        };
        if let Ok(mut sm) = self.settings_manager.lock() {
            sm.reload();
        }
        self._sync_queue_modes_from_settings().await;

        // Activate tools newly added to `defaultTools` (TS
        // `addedDefaultTools`). Tools removed from it stay active, and tools
        // switched off during the session stay off unless newly added.
        if self.uses_default_tools {
            let added: Vec<String> = self
                .settings_manager
                .lock()
                .map(|sm| sm.resolved_default_tools())
                .unwrap_or_default()
                .into_iter()
                .filter(|name| !previous_default_tools.contains(name))
                .collect();
            if !added.is_empty() {
                let mut names = self.get_active_tool_names().await;
                for name in added {
                    if self.tool_registry.iter().any(|tool| tool.name == name)
                        && !names.contains(&name)
                    {
                        names.push(name);
                    }
                }
                self.set_active_tools_by_name(&names).await;
            }
        }

        // TS `reload()` awaits `this._resourceLoader.reload()`. Extension
        // resource paths contributed during the session are applied first,
        // matching `extendResourcesFromExtensions("reload")`.
        let loaded = {
            let mut guard = self
                .resource_loader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(loader) = guard.as_mut() else {
                return;
            };
            if let Some(extra) = &self.extension_resource_paths {
                loader.extend_resources(extra.clone());
            }
            loader.reload()
        };

        let skills: Vec<SkillInfo> = loaded
            .skills
            .iter()
            .map(|s| SkillInfo {
                name: s.name.clone(),
                description: s.description.clone(),
                file_path: s.file_path.clone(),
                base_dir: s.base_dir.clone(),
                disable_model_invocation: s.disable_model_invocation,
            })
            .collect();
        let context_files: Vec<ContextFile> = loaded
            .context_files
            .iter()
            .map(|f| ContextFile {
                path: f.path.clone(),
                content: f.content.clone(),
            })
            .collect();

        // TS `_rebuildSystemPrompt` reads the freshly loaded skills/context.
        if let Some(mut opts) = self.system_prompt_options.clone() {
            let selected_tools = self
                .agent
                .state()
                .await
                .tools
                .iter()
                .map(|t| t.name.clone())
                .collect();
            opts.selected_tools = Some(selected_tools);
            opts.skills = Some(skills);
            opts.context_files = Some(context_files);
            let rebuilt = system_prompt::build_system_prompt(&opts);
            *self
                .base_system_prompt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = rebuilt.clone();
            self.agent.set_system_prompt(rebuilt).await;
        }
    }

    /// Sync queue modes from settings, matching TS syncQueueModesFromSettings().
    async fn _sync_queue_modes_from_settings(&self) {
        let modes = if let Ok(sm) = self.settings_manager.lock() {
            Some((sm.get_steering_mode(), sm.get_follow_up_mode()))
        } else {
            None
        };
        if let Some((steering, follow_up)) = modes {
            let steering_mode = match steering {
                crate::core::settings_manager::SteeringMode::All => {
                    pi_agent_core::types::QueueMode::All
                }
                crate::core::settings_manager::SteeringMode::OneAtATime => {
                    pi_agent_core::types::QueueMode::OneAtATime
                }
            };
            let follow_up_mode = match follow_up {
                crate::core::settings_manager::FollowUpMode::All => {
                    pi_agent_core::types::QueueMode::All
                }
                crate::core::settings_manager::FollowUpMode::OneAtATime => {
                    pi_agent_core::types::QueueMode::OneAtATime
                }
            };
            self.agent.set_steering_mode(steering_mode).await;
            self.agent.set_follow_up_mode(follow_up_mode).await;
        }
    }

    pub fn subscribe(&self, listener: AgentSessionEventListener) -> SessionEventUnsubscribeHandle {
        let mut listeners = self
            .event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = listeners.subscribe(listener);
        SessionEventUnsubscribeHandle {
            listeners: self.event_listeners.clone(),
            id,
        }
    }

    /// Internal cleanup: abort in-flight operations, disconnect from agent,
    /// and clear event listeners.
    ///
    /// This does NOT dispatch session_shutdown — that is the responsibility
    /// of AgentSessionRuntime::teardown_current(). Callers that use AgentSession
    /// directly (without AgentSessionRuntime) must dispatch session_shutdown
    /// themselves before calling this method.
    pub async fn dispose_inner(&self) {
        // Abort all in-flight operations
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.abort_retry();
            self.abort_compaction();
            self.abort_branch_summary();
            self.abort_bash();
        }));
        // agent.abort() is async, so we can't use catch_unwind
        self.agent.abort().await;
        // Disconnect from agent (drop the guard before awaiting so the
        // future stays Send).
        let handle = self
            ._agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.unsubscribe().await;
        }
        // Stop prompt cache warming (TS dispose: `onWarmed = undefined; cancel()`).
        if let Some(warmer) = &self.cache_warmer {
            let mut warmer = warmer.lock().await;
            warmer.on_warmed = None;
            warmer.cancel();
        }
        // Clear event listeners
        self.event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Prompt cache warming status for `/session` (TS `get cacheWarmingStatus`).
    pub async fn cache_warming_status(
        &self,
    ) -> Option<crate::core::cache_warmer::CacheWarmingStatus> {
        match &self.cache_warmer {
            Some(warmer) => Some(warmer.lock().await.status()),
            None => None,
        }
    }

    /// Reconcile warming after the persisted mode changed
    /// (TS `cacheWarmingModeChanged`).
    pub async fn cache_warming_mode_changed(&self) {
        if let Some(warmer) = &self.cache_warmer {
            warmer.lock().await.on_mode_changed();
        }
    }

    /// Replace the session manager and reload messages from the new session.
    /// This is a low-level operation; for full lifecycle management with
    /// extension events, use AgentSessionRuntime instead.
    pub fn replace_session_manager(&mut self, new_mgr: SessionManager) {
        *self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_mgr;
    }

    /// Create a new session (session manager level), matching the original
    /// simplified new_session(). For full lifecycle management with extension
    /// events and factory-based creation, use AgentSessionRuntime::new_session().
    ///
    /// Fires the TS lifecycle events in order:
    /// `session_before_switch(reason="new")` (can cancel) → `session_shutdown`
    /// → new manager. Returns `false` when an extension cancelled the switch.
    pub async fn session_mgr_new(&self, parent_session: Option<&str>) -> bool {
        use crate::core::session_manager::SessionManager as SM;

        // TS `emitBeforeSwitch("new")` — extensions can veto the replacement.
        if self.dispatch_before_switch("new", None).await {
            return false;
        }

        let session_dir = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_dir()
            .to_string_lossy()
            .to_string();
        let new_session_opts =
            parent_session.map(|p| crate::core::session_manager::NewSessionOptions {
                id: None,
                parent_session: Some(p.to_string()),
            });
        let new_mgr = SM::new(&self.cwd, &session_dir, None, true, new_session_opts);
        let target_file = new_mgr
            .get_session_file()
            .map(|p| p.to_string_lossy().into_owned());
        // TS `teardownCurrent("new", target)`.
        self.dispatch_shutdown("new", target_file.as_deref()).await;
        *self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_mgr;
        true
    }

    /// Switch to a different session file (session manager level), matching
    /// the original simplified switch_session(). For full lifecycle management
    /// with extension events and factory-based creation, use AgentSessionRuntime::switch_session().
    ///
    /// Fires `session_before_switch(reason="resume", target)` (can cancel) then
    /// `session_shutdown(reason="resume", target)`. `Ok(false)` means an
    /// extension cancelled the switch.
    pub async fn session_mgr_switch(
        &self,
        session_path: &str,
        cwd_override: Option<&str>,
    ) -> Result<bool, String> {
        use crate::core::session_manager::SessionManager as SM;
        let path = std::path::Path::new(session_path);
        if !path.exists() {
            return Err(format!("Session file not found: {}", session_path));
        }
        if !crate::core::session_manager::is_valid_session_file(path) {
            return Err(format!("Invalid session file: {}", session_path));
        }
        // TS `emitBeforeSwitch("resume", sessionPath)`.
        if self
            .dispatch_before_switch("resume", Some(session_path))
            .await
        {
            return Ok(false);
        }
        let session_dir = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_dir()
            .to_string_lossy()
            .to_string();
        let effective_cwd = cwd_override.unwrap_or(&self.cwd);
        let new_mgr = SM::new(effective_cwd, &session_dir, Some(session_path), true, None);
        // TS `teardownCurrent("resume", target)`.
        self.dispatch_shutdown("resume", Some(session_path)).await;
        *self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_mgr;
        self.load_messages_from_session().await;
        // The session changed: invalidate the JS extension runtime so stale
        // contexts are detected (assertActive / runtime.invalidate).
        if let Some(ref invalidate) = self.js_invalidator {
            invalidate();
        }
        Ok(true)
    }

    /// Fork the session at a specific entry (session manager level), matching
    /// the original simplified fork_session(). For full lifecycle management
    /// with extension events and factory-based creation, use AgentSessionRuntime::fork().
    ///
    /// `position` is TS `fork()`'s `"before" | "at"` (default `"before"`):
    /// - `before` — branch ends at the selected user message's parent, so the
    ///   message itself is **not** part of the new session (the caller puts its
    ///   text back into the editor);
    /// - `at` · branch ends at the selected entry.
    ///
    /// Fires `session_before_fork(entry_id, position)` (can cancel) then
    /// `session_shutdown(reason="fork", target)`.
    pub async fn session_mgr_fork(
        &self,
        entry_id: &str,
        position: Option<&str>,
    ) -> Result<crate::core::session_manager::ForkOutcome, String> {
        let position = position.unwrap_or("before");
        let entry = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_entry(entry_id)
            .cloned()
            .ok_or_else(|| format!("Invalid entry ID for forking: {entry_id}"))?;

        let (target_leaf_id, selected_text): (Option<String>, Option<String>) = if position == "at"
        {
            (Some(entry.id().to_string()), None)
        } else {
            // TS: "before" requires a user message entry.
            let crate::core::session_manager::SessionEntry::Message { message, .. } = &entry else {
                return Err("Invalid entry ID for forking".to_string());
            };
            if message.get("role").and_then(|r| r.as_str()) != Some("user") {
                return Err("Invalid entry ID for forking".to_string());
            }
            (
                entry.parent_id().map(str::to_string),
                extract_user_message_text(message),
            )
        };

        // TS `emitBeforeFork(entryId, { position })`.
        if self.dispatch_before_fork(entry_id, position).await {
            return Ok(crate::core::session_manager::ForkOutcome {
                cancelled: true,
                path: None,
                selected_text,
            });
        }

        let previous_file = self
            .get_session_file()
            .map(|p| p.to_string_lossy().into_owned());
        match target_leaf_id {
            Some(leaf) => {
                let path = self
                    .session_manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .create_branched_session(leaf.as_str(), None)?;
                // TS `teardownCurrent("fork", target)`, then switch to the branch.
                self.dispatch_shutdown("fork", Some(&path)).await;
                self.session_mgr_switch_inner(&path, None).await?;
                Ok(crate::core::session_manager::ForkOutcome {
                    cancelled: false,
                    path: Some(path),
                    selected_text,
                })
            }
            None => {
                // Forking before the first entry: TS creates an empty session
                // that records the parent session file. The file is written
                // lazily by `persist_entry_str` once content is appended, so
                // install the manager directly instead of round-tripping
                // through `session_mgr_switch` (which validates the file).
                let session_dir = self
                    .session_manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_session_dir()
                    .to_string_lossy()
                    .to_string();
                let opts = crate::core::session_manager::NewSessionOptions {
                    id: None,
                    parent_session: previous_file.clone(),
                };
                let new_mgr = crate::core::session_manager::SessionManager::new(
                    &self.cwd,
                    &session_dir,
                    None,
                    true,
                    Some(opts),
                );
                let path = new_mgr
                    .get_session_file()
                    .map(|p| p.to_string_lossy().into_owned());
                self.dispatch_shutdown("fork", path.as_deref()).await;
                *self
                    .session_manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = new_mgr;
                self.load_messages_from_session().await;
                if let Some(ref invalidate) = self.js_invalidator {
                    invalidate();
                }
                Ok(crate::core::session_manager::ForkOutcome {
                    cancelled: false,
                    path,
                    selected_text,
                })
            }
        }
    }

    /// Switch without dispatching `session_before_switch`/`session_shutdown`
    /// (used internally by [`Self::session_mgr_fork`] which already emitted
    /// them with the correct `fork` reason).
    async fn session_mgr_switch_inner(
        &self,
        session_path: &str,
        cwd_override: Option<&str>,
    ) -> Result<(), String> {
        use crate::core::session_manager::SessionManager as SM;
        let session_dir = self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session_dir()
            .to_string_lossy()
            .to_string();
        let effective_cwd = cwd_override.unwrap_or(&self.cwd);
        let new_mgr = SM::new(effective_cwd, &session_dir, Some(session_path), true, None);
        *self
            .session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_mgr;
        self.load_messages_from_session().await;
        if let Some(ref invalidate) = self.js_invalidator {
            invalidate();
        }
        Ok(())
    }

    /// Dispatch `session_before_switch` (returns `true` when an extension
    /// cancelled the replacement).
    pub async fn dispatch_before_switch(
        &self,
        reason: &str,
        target_session_file: Option<&str>,
    ) -> bool {
        let Some(registry) = self.get_extension_registry() else {
            return false;
        };
        crate::core::extensions::dispatcher::dispatch_session_before_switch(
            &registry,
            reason,
            target_session_file,
            &self.ext_ctx,
        )
        .await
    }

    /// Dispatch `session_before_fork` (returns `true` when cancelled).
    pub async fn dispatch_before_fork(&self, entry_id: &str, position: &str) -> bool {
        let Some(registry) = self.get_extension_registry() else {
            return false;
        };
        crate::core::extensions::dispatcher::dispatch_session_before_fork(
            &registry,
            entry_id,
            position,
            &self.ext_ctx,
        )
        .await
    }

    /// Dispatch `session_shutdown` (fire-and-forget) before a session is
    /// replaced or the process quits (TS `teardownCurrent` / `dispose`).
    pub async fn dispatch_shutdown(&self, reason: &str, target_session_file: Option<&str>) {
        let Some(registry) = self.get_extension_registry() else {
            return;
        };
        crate::core::extensions::dispatcher::dispatch_session_shutdown(
            &registry,
            reason,
            target_session_file,
            &self.ext_ctx,
        )
        .await;
    }
}

/// Extract the text of a user message (TS `extractUserMessageText`): string
/// content or the concatenated text blocks of an array.
fn extract_user_message_text(message: &serde_json::Value) -> Option<String> {
    if message.get("role").and_then(|r| r.as_str()) != Some("user") {
        return None;
    }
    let content = message.get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let blocks = content.as_array()?;
    let texts: Vec<String> = blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                block
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
            } else {
                None
            }
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    }
}

/// Validate and apply a `user_bash` handler result (TS 509ee2bd0 fail-closed
/// semantics): a handler must return exactly one of `{operations}` or
/// `{result}`. Invalid results and unsupported `operations` abort without
/// falling back to local execution.
fn interpret_user_bash_result(
    result: crate::core::extensions::UserBashResult,
) -> Result<crate::core::bash_executor::BashExecutorResult, String> {
    const INVALID: &str =
        "Invalid user_bash handler result: return exactly one of { operations } or { result }";
    match (result.operations.is_some(), result.result.is_some()) {
        (false, false) | (true, true) => Err(INVALID.to_string()),
        (true, false) => Err(
            "user_bash 'operations' are not supported in this port; the handler must return a { result }"
                .to_string(),
        ),
        (false, true) => {
            let value = result.result.unwrap_or(serde_json::Value::Null);
            serde_json::from_value(value).map_err(|e| format!("Invalid user_bash result: {e}"))
        }
    }
}

/// Apply boundary drafts to a session manager (TS `_applyBoundaryDrafts`).
/// Returns the appended entry ids.
fn apply_boundary_drafts(
    mgr: &mut crate::core::session_manager::SessionManager,
    drafts: &[pi_extension_api::SessionBoundaryDraft],
) -> Result<Vec<String>, String> {
    use pi_extension_api::SessionBoundaryDraft as D;
    let mut ids = Vec::new();
    for draft in drafts {
        let id = match draft {
            D::Custom { custom_type, data } => mgr.append_custom_entry(custom_type, data.clone()),
            D::CustomMessage {
                custom_type,
                content,
                display,
                details,
            } => mgr.append_custom_message_entry(
                custom_type,
                content.clone(),
                *display,
                details.clone(),
            ),
            D::ContextEdit {
                target_id,
                replacement,
            } => mgr.append_context_edit(target_id, replacement.clone())?,
            D::Compaction {
                summary,
                first_kept_entry_id,
                details,
                usage,
            } => {
                let tokens_before = crate::core::compaction::estimate_agent_messages_tokens(
                    &mgr.build_projected_context_messages(),
                );
                mgr.append_compaction(
                    summary,
                    first_kept_entry_id.as_deref(),
                    tokens_before,
                    details.clone(),
                    Some(true),
                    usage.clone(),
                )
            }
        };
        ids.push(id);
    }
    Ok(ids)
}

/// Build the boundary model-context preview with the pending drafts applied to
/// an in-memory session clone (TS `_buildBoundaryContext`). Returns `Err` when
/// a draft is invalid — the boundary dispatch then discards all drafts.
fn build_boundary_preview(
    sm: &crate::core::session_manager::SessionManager,
    drafts: &[pi_extension_api::SessionBoundaryDraft],
    pending_messages: Vec<serde_json::Value>,
    boundary: pi_extension_api::BoundaryKind,
    has_queued_messages: bool,
    pending_custom_context: bool,
) -> Result<pi_extension_api::BoundaryContextPreview, String> {
    use pi_extension_api::BoundaryKind;

    let mut preview = sm.preview_clone();
    apply_boundary_drafts(&mut preview, drafts)?;
    let projection = preview.build_session_projection();
    let context_entries: Vec<serde_json::Value> = projection
        .entries
        .iter()
        .map(|e| serde_json::to_value(&e.source_entry).unwrap_or(serde_json::Value::Null))
        .collect();
    let agent_messages = preview.build_projected_context_messages();
    let llm = crate::core::messages::convert_to_llm(&agent_messages);
    let llm_messages: Vec<serde_json::Value> = llm
        .iter()
        .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null))
        .collect();
    // TS `_buildBoundaryContext`: a context can continue when it holds
    // non-system content that does not end on an assistant message, or when a
    // queued message would drive the next turn.
    let final_is_assistant = matches!(
        llm.last(),
        Some(pi_agent_core::pi_ai_types::Message::Assistant { .. })
    );
    let has_non_system_context = llm
        .iter()
        .any(|m| !matches!(m, pi_agent_core::pi_ai_types::Message::System { .. }));
    let context_can_continue = has_non_system_context && !final_is_assistant;
    let queued_can_continue = match boundary {
        BoundaryKind::TurnEnd => has_queued_messages,
        BoundaryKind::AgentBeforeSettle => final_is_assistant && has_queued_messages,
    };
    let can_continue = context_can_continue || pending_custom_context || queued_can_continue;
    Ok(pi_extension_api::BoundaryContextPreview {
        context_entries,
        context_messages: projection.messages,
        llm_messages,
        pending_messages,
        can_continue,
    })
}

/// Whether an assistant message is a retryable error, matching TS
/// `_isRetryableError`: context overflow is handled by compaction, not retry
/// (full `isContextOverflow` detection: error patterns + silent usage
/// overflow + length-stop overflow).
fn is_retryable_error(message: &AgentMessage, context_window: u64) -> bool {
    if let AgentMessage::Assistant {
        content,
        api,
        provider,
        model,
        usage,
        stop_reason,
        error_message,
        timestamp,
    } = message
    {
        if stop_reason != &Some(pi_agent_core::pi_ai_types::StopReason::Error) {
            return false;
        }
        if let Some(ref err_msg) = error_message {
            // Context overflow is handled by compaction, not retry. A zero
            // context window disables the usage-based overflow cases
            // (matching TS `this.model?.contextWindow ?? 0`).
            let cw = if context_window > 0 {
                Some(context_window)
            } else {
                None
            };
            let msg = pi_agent_core::pi_ai_types::AssistantMessage {
                provider_thinking_level: None,
                content: content.clone(),
                api: api.clone(),
                provider: provider.clone(),
                model: model.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: usage.clone(),
                stop_reason: stop_reason
                    .clone()
                    .unwrap_or(pi_agent_core::pi_ai_types::StopReason::Stop),
                error_message: error_message.clone(),
                raw_stop_reason: None,
                end_turn: None,
                timestamp: *timestamp,

                deferred: None,
            };
            if pi_agent_core::pi_ai::utils::overflow::is_context_overflow(&msg, cw) {
                return false;
            }
            return is_retryable_error_message(err_msg);
        }
    }
    false
}

/// Whether the agent will retry after an agent_end, matching TS
/// `_willRetryAfterAgentEnd`: retry must be enabled and under the attempt
/// cap, and the last assistant message (searched from the end) must be a
/// retryable error.
fn will_retry_after_agent_end(
    messages: &[AgentMessage],
    retry_attempt: u32,
    retry_settings: &crate::core::settings_manager::RetrySettings,
    context_window: u64,
) -> bool {
    if !retry_settings.enabled.unwrap_or(true)
        || retry_attempt >= retry_settings.max_retries.unwrap_or(3)
    {
        return false;
    }
    for message in messages.iter().rev() {
        if let AgentMessage::Assistant { .. } = message {
            return is_retryable_error(message, context_window);
        }
    }
    false
}

/// Whether an error message matches a retryable transient provider/transport
/// error (quota/billing errors are not retryable). Shared by the agent_end
/// will_retry computation and `_is_retryable_error`.
///
/// Delegates to the single classifier in `pi-ai` (TS has one
/// `isRetryableAssistantError` too). Keeping a second copy here previously let
/// the agent list drift from the compaction-retry list — it was missing TS
/// patterns such as `520`/`currently experiencing high demand` — and made
/// Rust-specific transport wording (`error sending request for url ...`) look
/// non-retryable, so a transient network drop ended the agent run instead of
/// being retried.
fn is_retryable_error_message(error_message: &str) -> bool {
    pi_agent_core::pi_ai::utils::retry::is_retryable_error_message(error_message)
}

/// Accumulate token/cost totals from a usage JSON value (matching TS
/// `addUsageToTotals`).
fn add_usage_to_totals(tokens: &mut TokenUsage, cost: &mut f64, usage: &serde_json::Value) {
    let obj = usage.as_object();
    let get = |key: &str| {
        obj.and_then(|o| o.get(key))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    };
    tokens.input += get("input");
    tokens.output += get("output");
    tokens.cache_read += get("cacheRead");
    tokens.cache_write += get("cacheWrite");
    if let Some(cost_total) = obj
        .and_then(|o| o.get("cost"))
        .and_then(|c| c.get("total"))
        .and_then(|v| v.as_f64())
    {
        *cost += cost_total;
    }
}

/// Compute session statistics from session entries, matching TS
/// `getSessionStats()`: message counts, tool-call count (content block type
/// "toolCall"), and token/cost totals accumulated from assistant, toolResult,
/// compaction and branch-summary usage.
fn compute_session_stats(
    entries: Vec<&crate::core::session_manager::SessionEntry>,
) -> (usize, usize, usize, usize, usize, TokenUsage, f64) {
    let mut user_messages = 0;
    let mut assistant_messages = 0;
    let mut tool_calls = 0;
    let mut tool_results = 0;
    let mut total_messages = 0;
    let mut tokens = TokenUsage::default();
    let mut cost = 0.0;

    for entry in entries {
        match entry {
            // Compaction / branch-summary entries contribute their usage.
            crate::core::session_manager::SessionEntry::Compaction { usage, .. }
            | crate::core::session_manager::SessionEntry::BranchSummary { usage, .. } => {
                if let Some(usage) = usage {
                    add_usage_to_totals(&mut tokens, &mut cost, usage);
                }
            }
            crate::core::session_manager::SessionEntry::Message { message, .. } => {
                total_messages += 1;
                if let Some(role) = message.get("role").and_then(|v| v.as_str()) {
                    match role {
                        "user" => user_messages += 1,
                        "assistant" => {
                            assistant_messages += 1;
                            // Count tool calls within assistant messages
                            // (content block type is "toolCall", matching
                            // TS which checks c.type === "toolCall").
                            if let Some(content) = message.get("content") {
                                if let Some(blocks) = content.as_array() {
                                    for block in blocks {
                                        if block.get("type").and_then(|v| v.as_str())
                                            == Some("toolCall")
                                        {
                                            tool_calls += 1;
                                        }
                                    }
                                }
                            }
                            if let Some(usage) = message.get("usage") {
                                add_usage_to_totals(&mut tokens, &mut cost, usage);
                            }
                        }
                        "toolResult" => {
                            tool_results += 1;
                            if let Some(usage) = message.get("usage") {
                                add_usage_to_totals(&mut tokens, &mut cost, usage);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_write;
    (
        user_messages,
        assistant_messages,
        tool_calls,
        tool_results,
        total_messages,
        tokens,
        cost,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::core::session_manager::SessionEntry;

    /// Regression: session-event unsubscribe used to replace the slot with a
    /// no-op, so repeated subscribe/unsubscribe (ACP per prompt, RPC session
    /// switches) grew the listener list for the session's lifetime.
    #[test]
    fn session_listener_unsubscribe_removes_slot() {
        let mut registry = SessionListenerRegistry::default();
        let id = registry.subscribe(Arc::new(|_event| {}));
        assert_eq!(registry.iter().count(), 1);
        registry.unsubscribe(id);
        assert_eq!(registry.iter().count(), 0);
        assert!(registry.listeners.is_empty());
    }

    /// Minimal session for the settle-path tests. No provider is reachable, so
    /// a run that actually starts fails; the tests only observe dispatch order
    /// and deferral.
    /// Session whose manager is persisted into a temp dir (fork needs real
    /// session files).
    async fn build_persisted_test_session(dir: &tempfile::TempDir) -> (AgentSession, ()) {
        let cwd = dir.path().to_str().unwrap().to_string();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut session_manager = crate::core::session_manager::SessionManager::new(
            &cwd,
            session_dir.to_str().unwrap(),
            None,
            true,
            None,
        );
        let _first = session_manager
            .append_message(serde_json::json!({"role":"user","content":"first","timestamp":1}));
        let _reply = session_manager.append_message(serde_json::json!({
            "role":"assistant",
            "content":[{"type":"text","text":"ok"}],
            "api":"anthropic-messages","provider":"anthropic","model":"test-model",
            "usage":{},"stopReason":"stop","timestamp":2
        }));
        let _second = session_manager
            .append_message(serde_json::json!({"role":"user","content":"second","timestamp":3}));
        let session = build_test_session_with_manager(dir, session_manager).await;
        (session, ())
    }

    async fn build_test_session_with_manager(
        dir: &tempfile::TempDir,
        session_manager: crate::core::session_manager::SessionManager,
    ) -> AgentSession {
        let cwd = dir.path().to_str().unwrap().to_string();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let settings_manager = crate::core::settings_manager::SettingsManager::create(
            &cwd,
            Some(agent_dir.to_str().unwrap()),
        );
        let model_registry = crate::core::model_registry::ModelRegistry::new(
            crate::core::model_registry::ModelRegistry::builtin_models_list(),
        );
        let model = model_registry
            .get_available()
            .into_iter()
            .next()
            .unwrap_or_else(|| pi_agent_core::pi_ai_types::Model {
                input_limits: None,
                prompt_cache: None,
                id: "test-model".to_string(),
                name: "Test Model".to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                reasoning: false,
                thinking_level_map: None,
                input: Vec::new(),
                cost: pi_agent_core::pi_ai_types::ModelCost::default(),
                context_window: 128_000,
                max_tokens: 4096,
                sampling_params: None,
                headers: None,
                compat: None,
            });
        AgentSession::new(
            session_manager,
            settings_manager,
            model_registry,
            AgentSessionConfig {
                cwd,
                agent_dir: agent_dir.to_string_lossy().to_string(),
                model,
                thinking_level: "medium".to_string(),
                custom_prompt: None,
                append_system_prompt: None,
                selected_tools: None,
                tool_snippets: None,
                prompt_guidelines: None,
                context_files: Vec::new(),
                skills: Vec::new(),
                session_name: None,
                stream_fn: None,
                convert_to_llm: None,
                initial_active_tool_names: None,
                uses_default_tools: false,
                allowed_tool_names: None,
                excluded_tool_names: None,
                extension_registry: None,
                session_start_reason: "startup".to_string(),
                trust_override: None,
                default_project_trust: None,
                ui_context: None,
                custom_tools: None,
                tools_options: None,
                resource_loader: None,
                extension_state_view: None,
                extension_action_rx: None,
            },
        )
        .await
    }

    /// TS `fork(entryId)` defaults to `position: "before"`: the branch ends at
    /// the selected user message's **parent**, so re-submitting the returned
    /// text does not duplicate it.
    #[tokio::test]
    async fn fork_before_excludes_selected_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let (session, ()) = build_persisted_test_session(&dir).await;

        let user_entries: Vec<String> = session
            .get_session_manager()
            .get_entries()
            .iter()
            .filter(|e| match e {
                SessionEntry::Message { message, .. } => {
                    message.get("role").and_then(|r| r.as_str()) == Some("user")
                }
                _ => false,
            })
            .map(|e| e.id().to_string())
            .collect();
        let second_user = user_entries.last().cloned().unwrap();

        let outcome = session.session_mgr_fork(&second_user, None).await.unwrap();
        assert!(!outcome.cancelled);
        assert_eq!(
            outcome.selected_text.as_deref(),
            Some("second"),
            "selected text is handed back to the caller"
        );

        let messages = session.get_messages().await;
        let texts: Vec<String> = messages
            .iter()
            .filter_map(|m| match m {
                AgentMessage::User { content, .. } => Some(
                    content
                        .iter()
                        .filter_map(|b| match b {
                            pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } => {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "first"),
            "kept earlier turns: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "second"),
            "the forked-before message must not be in the new session: {texts:?}"
        );
    }

    /// `position: "at"` (TS `/clone`) keeps the selected entry.
    #[tokio::test]
    async fn fork_at_keeps_selected_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (session, ()) = build_persisted_test_session(&dir).await;
        let leaf = session
            .get_session_manager()
            .get_leaf_id()
            .map(str::to_string)
            .unwrap();

        let outcome = session.session_mgr_fork(&leaf, Some("at")).await.unwrap();
        assert!(!outcome.cancelled);
        assert!(
            outcome.selected_text.is_none(),
            "at-fork has no selected text"
        );
        let messages = session.get_messages().await;
        assert_eq!(messages.len(), 3, "all three entries kept: {messages:?}");
    }

    async fn build_settle_test_session(
        registry: Option<Arc<crate::core::extensions::ExtensionRegistry>>,
    ) -> AgentSession {
        build_settle_test_session_with_stream(registry, None).await
    }

    async fn build_settle_test_session_with_stream(
        registry: Option<Arc<crate::core::extensions::ExtensionRegistry>>,
        stream_fn: Option<pi_agent_core::types::StreamFn>,
    ) -> AgentSession {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap().to_string();
        let session_manager =
            crate::core::session_manager::SessionManager::new(&cwd, &cwd, None, false, None);
        // Point the agent dir at the temp directory: settings setters persist,
        // and a test must never write into the real agent dir.
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let settings_manager = crate::core::settings_manager::SettingsManager::create(
            &cwd,
            Some(agent_dir.to_str().unwrap()),
        );
        let model_registry = crate::core::model_registry::ModelRegistry::new(
            crate::core::model_registry::ModelRegistry::builtin_models_list(),
        );
        let model = model_registry
            .get_available()
            .into_iter()
            .next()
            .unwrap_or_else(|| pi_agent_core::pi_ai_types::Model {
                input_limits: None,
                prompt_cache: None,
                id: "test-model".to_string(),
                name: "Test Model".to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                reasoning: false,
                thinking_level_map: None,
                input: Vec::new(),
                cost: pi_agent_core::pi_ai_types::ModelCost::default(),
                context_window: 128_000,
                max_tokens: 4096,
                sampling_params: None,
                headers: None,
                compat: None,
            });
        AgentSession::new(
            session_manager,
            settings_manager,
            model_registry,
            AgentSessionConfig {
                cwd,
                agent_dir: agent_dir.to_string_lossy().to_string(),
                model,
                thinking_level: "medium".to_string(),
                custom_prompt: None,
                append_system_prompt: None,
                selected_tools: None,
                tool_snippets: None,
                prompt_guidelines: None,
                context_files: Vec::new(),
                skills: Vec::new(),
                session_name: None,
                stream_fn,
                convert_to_llm: None,
                initial_active_tool_names: None,
                uses_default_tools: false,
                allowed_tool_names: None,
                excluded_tool_names: None,
                extension_registry: registry,
                session_start_reason: "startup".to_string(),
                trust_override: None,
                default_project_trust: None,
                ui_context: None,
                custom_tools: None,
                tools_options: None,
                resource_loader: None,
                extension_state_view: None,
                extension_action_rx: None,
            },
        )
        .await
    }

    /// Extensions observe `agent_settled` before session listeners
    /// (TS `_emitAgentSettled`).
    #[tokio::test]
    async fn agent_settled_fires_extensions_before_session_listeners() {
        use pi_extension_api::hook::HookHandler;

        struct Recorder(Arc<std::sync::Mutex<Vec<&'static str>>>);
        #[async_trait::async_trait]
        impl HookHandler for Recorder {
            fn name(&self) -> &'static str {
                "recorder"
            }
            async fn on_agent_settled(&self, _ctx: Option<&pi_extension_api::ExtensionContext>) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("extension");
            }
        }

        let order: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = crate::core::extensions::ExtensionRegistry::new();
        registry.register(
            Box::new(Recorder(order.clone())),
            pi_extension_api::create_builtin_source_info("test"),
        );
        let session = build_settle_test_session(Some(Arc::new(registry))).await;
        {
            let order = order.clone();
            session.subscribe_session_events(Arc::new(move |event| {
                if matches!(event, AgentSessionEvent::AgentSettled) {
                    order
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("session");
                }
            }));
        }

        session.run_settled_continuations().await;

        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["extension", "session"]
        );
    }

    /// While a run is active, a context-only custom message is queued and only
    /// appended at a safe boundary; omitting `triggerTurn` still steers
    /// (TS `sendCustomMessage` branches).
    #[tokio::test]
    async fn custom_message_during_run_is_flushed_at_a_boundary() {
        let session = build_settle_test_session(None).await;
        *session
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;

        let send = |opts: serde_json::Value| {
            session.ext_ctx.runtime.send_message.clone()(
                serde_json::json!({"type": "note"}).to_string(),
                Some(opts),
            )
        };
        // No `triggerTurn` while running: steer, do not queue as context.
        send(serde_json::json!({}));
        for _ in 0..100 {
            if !session.agent.peek_queued_messages().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            !session.agent.peek_queued_messages().await.is_empty(),
            "a missing triggerTurn steers while running"
        );

        // Explicit `triggerTurn: false`: queue until a safe boundary.
        send(serde_json::json!({"triggerTurn": false}));
        for _ in 0..100 {
            if !session
                .pending_custom_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            session
                .pending_custom_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "queued while the run is active"
        );
        assert!(
            !session
                .get_session_manager()
                .build_projected_context_messages()
                .iter()
                .any(|m| matches!(m, AgentMessage::Custom { .. })),
            "not appended before a boundary"
        );

        session._flush_pending_custom_messages().await;

        assert!(session
            .pending_custom_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty());
        assert!(
            session
                .get_session_manager()
                .build_projected_context_messages()
                .iter()
                .any(|m| matches!(m, AgentMessage::Custom { .. })),
            "the flush appends it"
        );
    }

    /// A thinking-level change is session-scoped unless the caller asks to
    /// persist it, so a session never rewrites the global default on its own
    /// (TS #8356).
    #[tokio::test]
    async fn thinking_level_changes_are_session_scoped() {
        let session = build_settle_test_session(None).await;
        let settings = Arc::clone(&session.settings_manager);
        let default_level =
            |s: &Arc<std::sync::Mutex<crate::core::settings_manager::SettingsManager>>| {
                s.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_default_thinking_level()
                    .map(std::string::ToString::to_string)
            };
        assert_eq!(default_level(&settings), None, "fresh settings");

        session.set_thinking_level("high", false).await;
        assert_eq!(
            default_level(&settings),
            None,
            "a session-scoped change must not rewrite the global default"
        );

        session.set_thinking_level("high", true).await;
        assert!(
            default_level(&settings).is_some(),
            "an explicit persist writes the global default"
        );
    }

    /// A per-model default thinking level wins over the global default when
    /// switching to that model (TS #8356).
    #[tokio::test]
    async fn model_switch_prefers_the_per_model_thinking_level() {
        let session = build_settle_test_session(None).await;
        let mut target = session.agent.model().await;
        target.id = "claude-sonnet-5".to_string();
        target.provider = "anthropic".to_string();

        // Only the global default is set.
        session
            .settings_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_default_thinking_level("low");
        assert_eq!(
            session
                ._get_thinking_level_for_model_switch(None, Some(&target))
                .await,
            "low"
        );

        // The target model's own default takes priority.
        session
            .settings_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_model_thinking_level("anthropic", "claude-sonnet-5", "high");
        assert_eq!(
            session
                ._get_thinking_level_for_model_switch(None, Some(&target))
                .await,
            "high",
            "per-model override wins over the global default"
        );

        // An explicit level still wins over both.
        assert_eq!(
            session
                ._get_thinking_level_for_model_switch(Some("medium"), Some(&target))
                .await,
            "medium"
        );

        // Another model keeps the global default.
        let mut other = target.clone();
        other.id = "gpt-5.5".to_string();
        other.provider = "openai".to_string();
        assert_eq!(
            session
                ._get_thinking_level_for_model_switch(None, Some(&other))
                .await,
            "low"
        );
    }

    /// Tree navigation is rejected while a run or a compaction is in flight
    /// (TS #9179).
    #[tokio::test]
    async fn navigate_tree_is_rejected_while_busy() {
        let session = build_settle_test_session(None).await;
        session
            .get_session_manager()
            .append_message(serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "hi"}],
                "timestamp": 0
            }));
        assert!(
            session.navigate_tree("root").await,
            "an idle session navigates"
        );

        // A running agent blocks navigation.
        *session
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        assert!(
            !session.navigate_tree("root").await,
            "a running agent must not navigate the tree"
        );
        *session
            .is_agent_run_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;

        // So does an active compaction.
        let (tx, _rx) = tokio::sync::watch::channel(false);
        *session
            .compaction_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
        assert!(
            !session.navigate_tree("root").await,
            "an active compaction must not navigate the tree"
        );
    }

    /// An extension tool without an object parameter schema is dropped instead
    /// of breaking provider requests, and the extension registry reports it as
    /// a load error (TS #9300).
    #[tokio::test]
    async fn extension_tools_without_an_object_schema_are_rejected() {
        use pi_extension_api::hook::HookHandler;

        struct SchemaLessTool;
        #[async_trait::async_trait]
        impl HookHandler for SchemaLessTool {
            fn name(&self) -> &'static str {
                "schema_less"
            }
            fn register_tools(&self, tools: &mut pi_extension_api::ToolRegistry) {
                tools.register(
                    "noop",
                    pi_extension_api::ToolDefinition {
                        name: "noop".into(),
                        description: "Do nothing".into(),
                        ..Default::default()
                    },
                );
            }
        }

        let mut registry = crate::core::extensions::ExtensionRegistry::new();
        registry.register(
            Box::new(SchemaLessTool),
            pi_extension_api::create_builtin_source_info("schema_less"),
        );
        let errors = registry.validate_tools();
        assert_eq!(errors.len(), 1, "the registry reports the offending tool");
        assert!(
            errors[0].contains("must define an object parameter schema"),
            "unexpected message: {}",
            errors[0]
        );

        // The session drops it from the tool list it sends to providers.
        let session = build_settle_test_session(Some(Arc::new(registry))).await;
        assert!(
            !session
                .agent
                .state()
                .await
                .tools
                .iter()
                .any(|t| t.name == "noop"),
            "a schema-less tool must not reach the provider"
        );
    }

    /// A session request restarts prompt cache warming; requests with another
    /// routing id (compaction, summaries) leave the entry alone
    /// (TS sdk.ts `streamFn`).
    #[tokio::test]
    async fn only_session_requests_start_cache_warming() {
        let session = build_settle_test_session(None).await;
        let stream_fn = session
            .agent
            .get_stream_fn()
            .expect("the agent always has a stream function");
        let session_id = session.get_session_manager().get_session_id().to_string();

        fn pi_ai_core_text(text: &str) -> pi_agent_core::pi_ai_types::ContentBlock {
            pi_agent_core::pi_ai_types::ContentBlock::text(text)
        }
        let warmable_model = || {
            let mut model = pi_agent_core::pi_ai_types::Model {
                input_limits: None,
                id: "claude-sonnet-5".into(),
                name: "Claude Sonnet 5".into(),
                api: "anthropic-messages".into(),
                provider: "anthropic".into(),
                base_url: "https://api.anthropic.com".into(),
                reasoning: false,
                thinking_level_map: None,
                input: vec!["text".into()],
                cost: pi_agent_core::pi_ai_types::ModelCost::default(),
                prompt_cache: None,
                context_window: 200_000,
                max_tokens: 8192,
                sampling_params: None,
                headers: None,
                compat: None,
            };
            model.prompt_cache = Some(pi_ai::types::ModelPromptCache {
                short: Some(300),
                long: Some(3600),
            });
            model
        };
        let context = || pi_agent_core::pi_ai_types::Context {
            system_prompt: None,
            messages: vec![pi_agent_core::pi_ai_types::Message::User {
                content: vec![pi_ai_core_text("hi")],
                timestamp: 0,
            }],
            tools: None,
        };

        // Compaction and summary requests keep their own routing id.
        let other = pi_agent_core::types::StreamFnOptions {
            session_id: Some("compaction-routing-id".to_string()),
            ..Default::default()
        };
        let _ = stream_fn(warmable_model(), context(), None, other).await;
        assert_eq!(
            session
                .cache_warming_status()
                .await
                .unwrap()
                .reason
                .as_deref(),
            Some("waiting for first request"),
            "a foreign routing id must not start warming"
        );

        // A session request arms a refresh.
        let session_request = pi_agent_core::types::StreamFnOptions {
            session_id: Some(session_id),
            ..Default::default()
        };
        let _ = stream_fn(warmable_model(), context(), None, session_request).await;
        let status = session.cache_warming_status().await.unwrap();
        assert_ne!(
            status.reason.as_deref(),
            Some("waiting for first request"),
            "a session request starts warming"
        );
    }

    /// A run requested while `agent_settled` is being dispatched is queued
    /// instead of starting inside the dispatch (TS `_deferredSettledActions`).
    #[tokio::test]
    async fn prompt_during_agent_settled_dispatch_is_deferred() {
        let session = build_settle_test_session(None).await;
        *session
            .is_emitting_agent_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;

        session
            .prompt("from a settled handler", None)
            .await
            .unwrap();

        let queued = session
            .deferred_settled_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(queued.len(), 1, "the run must be queued, not started");
        assert!(matches!(
            queued[0],
            DeferredSettledAction::Prompt { ref text, .. } if text == "from a settled handler"
        ));
        drop(queued);
        assert!(
            !*session
                .is_agent_run_active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            "dispatching handlers must not start a run"
        );
    }

    #[test]
    fn apply_and_preview_boundary_drafts() {
        use pi_extension_api::SessionBoundaryDraft as D;

        let dir = tempfile::tempdir().unwrap();
        let mut mgr = crate::core::session_manager::SessionManager::new(
            "/tmp/test",
            dir.path().to_str().unwrap(),
            None,
            false,
            None,
        );
        let user_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0
        }));

        // Preview applies the draft to an in-memory clone only.
        let drafts = vec![D::ContextEdit {
            target_id: user_id.clone(),
            replacement: serde_json::Value::Null,
        }];
        let preview = build_boundary_preview(
            &mgr,
            &drafts,
            vec![],
            pi_extension_api::BoundaryKind::TurnEnd,
            false,
            false,
        )
        .unwrap();
        assert!(preview.context_messages.is_empty(), "omitted in preview");
        assert_eq!(
            mgr.build_projected_context_messages().len(),
            1,
            "real manager unaffected until commit"
        );

        // Commit custom + custom_message + context_edit drafts.
        let commit = vec![
            D::Custom {
                custom_type: "x".into(),
                data: None,
            },
            D::CustomMessage {
                custom_type: "note".into(),
                content: serde_json::json!([{"type": "text", "text": "n"}]),
                display: true,
                details: None,
            },
            D::ContextEdit {
                target_id: user_id,
                replacement: serde_json::Value::Null,
            },
        ];
        let ids = apply_boundary_drafts(&mut mgr, &commit).unwrap();
        assert_eq!(ids.len(), 3);
        assert!(
            !mgr.build_projected_context_messages()
                .iter()
                .any(|m| matches!(m, pi_agent_core::types::AgentMessage::User { .. })),
            "user omitted after commit"
        );
    }

    /// TS `_buildBoundaryContext`: a boundary continuation is only runnable when
    /// the context holds non-system content that does not end on an assistant
    /// message, or a queued message would drive the next turn (the queued
    /// allowance differs per boundary).
    #[test]
    fn boundary_preview_can_continue_matches_ts() {
        use pi_extension_api::BoundaryKind;

        let dir = tempfile::tempdir().unwrap();
        let mut mgr = crate::core::session_manager::SessionManager::new(
            "/tmp/test",
            dir.path().to_str().unwrap(),
            None,
            false,
            None,
        );
        let preview = |mgr: &crate::core::session_manager::SessionManager,
                       boundary: BoundaryKind,
                       queued: bool| {
            build_boundary_preview(mgr, &[], vec![], boundary, queued, false)
                .unwrap()
                .can_continue
        };

        // Empty transcript: `turn_end` still continues for a queued message,
        // `agent_before_settle` needs an assistant message to follow.
        assert!(!preview(&mgr, BoundaryKind::TurnEnd, false));
        assert!(preview(&mgr, BoundaryKind::TurnEnd, true));
        assert!(!preview(&mgr, BoundaryKind::AgentBeforeSettle, true));

        // User message last: runnable without any queued message.
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0
        }));
        assert!(preview(&mgr, BoundaryKind::TurnEnd, false));
        assert!(preview(&mgr, BoundaryKind::AgentBeforeSettle, false));

        // Assistant message last: only a queued message makes it runnable.
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "api": "anthropic-messages",
            "provider": "anthropic",
            "model": "m",
            "usage": {},
            "stopReason": "stop",
            "timestamp": 1
        }));
        assert!(!preview(&mgr, BoundaryKind::TurnEnd, false));
        assert!(!preview(&mgr, BoundaryKind::AgentBeforeSettle, false));
        assert!(preview(&mgr, BoundaryKind::TurnEnd, true));
        assert!(preview(&mgr, BoundaryKind::AgentBeforeSettle, true));
    }

    /// A transcript holding only system content is not runnable: `turn_end`
    /// still allows the queued-message continuation, `agent_before_settle` does
    /// not (TS `_buildBoundaryContext`).
    #[test]
    fn boundary_preview_system_only_context_differs_per_boundary() {
        use pi_extension_api::BoundaryKind;

        let dir = tempfile::tempdir().unwrap();
        let mut mgr = crate::core::session_manager::SessionManager::new(
            "/tmp/test",
            dir.path().to_str().unwrap(),
            None,
            false,
            None,
        );
        let user_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0
        }));
        // Omit the only non-system message: the context is system-only.
        let drafts = vec![pi_extension_api::SessionBoundaryDraft::ContextEdit {
            target_id: user_id,
            replacement: serde_json::Value::Null,
        }];
        let can_continue = |boundary, queued| {
            build_boundary_preview(&mgr, &drafts, vec![], boundary, queued, false)
                .unwrap()
                .can_continue
        };
        assert!(!can_continue(BoundaryKind::TurnEnd, false));
        assert!(can_continue(BoundaryKind::TurnEnd, true));
        assert!(!can_continue(BoundaryKind::AgentBeforeSettle, true));
    }

    #[test]
    fn interpret_user_bash_result_fails_closed() {
        use crate::core::extensions::UserBashResult;

        // Exactly one of operations/result is required.
        assert!(interpret_user_bash_result(UserBashResult {
            operations: None,
            result: None
        })
        .is_err());
        assert!(interpret_user_bash_result(UserBashResult {
            operations: Some(serde_json::json!({ "exec": true })),
            result: Some(serde_json::json!({ "output": "x" }))
        })
        .is_err());
        // `operations` is unsupported -> fail closed rather than run locally.
        assert!(interpret_user_bash_result(UserBashResult {
            operations: Some(serde_json::json!({ "exec": true })),
            result: None
        })
        .is_err());
        // Valid full result is used verbatim.
        let ok = interpret_user_bash_result(UserBashResult {
            operations: None,
            result: Some(serde_json::json!({
                "output": "hi",
                "exitCode": 0,
                "cancelled": false,
                "truncated": false,
                "fullOutputPath": null
            })),
        })
        .unwrap();
        assert_eq!(ok.output, "hi");
        assert_eq!(ok.exit_code, Some(0));
        // Malformed result JSON fails closed.
        assert!(interpret_user_bash_result(UserBashResult {
            operations: None,
            result: Some(serde_json::json!(42))
        })
        .is_err());
    }

    fn message_entry(
        role: &str,
        content: serde_json::Value,
        usage: Option<serde_json::Value>,
    ) -> SessionEntry {
        let mut msg = serde_json::json!({ "role": role, "content": content });
        if let Some(u) = usage {
            msg["usage"] = u;
        }
        SessionEntry::Message {
            id: "id".into(),
            parent_id: None,
            timestamp: "0".into(),
            message: msg,
        }
    }

    /// Tool calls are counted from content blocks with type "toolCall"
    /// (matching TS `c.type === "toolCall"`), not "tool_use".
    #[test]
    fn session_stats_counts_tool_calls_from_toolcall_blocks() {
        let entries = [
            message_entry(
                "assistant",
                serde_json::json!([
                    { "type": "text", "text": "hi" },
                    { "type": "toolCall", "id": "c1", "name": "bash", "arguments": {} },
                    { "type": "toolCall", "id": "c2", "name": "read", "arguments": {} }
                ]),
                None,
            ),
            message_entry("toolResult", serde_json::json!([]), None),
            message_entry(
                "user",
                serde_json::json!([{ "type": "text", "text": "q" }]),
                None,
            ),
        ];
        let (user, assistant, tool_calls, tool_results, total, _, _) =
            compute_session_stats(entries.iter().collect());
        assert_eq!(user, 1);
        assert_eq!(assistant, 1);
        assert_eq!(tool_calls, 2);
        assert_eq!(tool_results, 1);
        // total_messages counts message entries only (not tool calls).
        assert_eq!(total, 3);
    }

    /// Usage from assistant, toolResult, compaction and branch-summary entries
    /// is accumulated into token/cost totals (matching TS addUsageToTotals).
    #[test]
    fn session_stats_accumulates_usage_and_cost() {
        let usage = |input: u64, output: u64, cost: f64| {
            serde_json::json!({
                "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
                "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost }
            })
        };
        let entries = [
            message_entry(
                "assistant",
                serde_json::json!([]),
                Some(usage(100, 50, 0.5)),
            ),
            message_entry("toolResult", serde_json::json!([]), Some(usage(10, 0, 0.1))),
            SessionEntry::Compaction {
                id: "c".into(),
                parent_id: None,
                timestamp: "1".into(),
                summary: "s".into(),
                first_kept_entry_id: "x".into(),
                tokens_before: 0,
                details: None,
                usage: Some(usage(200, 100, 1.0)),
                from_hook: None,
                system_message: None,
            },
        ];
        let (_, _, _, _, _, tokens, cost) = compute_session_stats(entries.iter().collect());
        assert_eq!(tokens.input, 310);
        assert_eq!(tokens.output, 150);
        assert_eq!(tokens.total, 460);
        assert!((cost - 1.6).abs() < 1e-9);
    }

    /// Quota/billing errors are not retryable; transient errors are.
    #[test]
    fn retryable_error_message_classification() {
        assert!(is_retryable_error_message(
            "529 overloaded_error: Overloaded"
        ));
        assert!(is_retryable_error_message(
            "network error: connection refused"
        ));
        assert!(!is_retryable_error_message(
            "insufficient_quota: out of credits"
        ));
        assert!(!is_retryable_error_message("billing issue on account"));
        assert!(!is_retryable_error_message("Monthly usage limit reached"));
        // opencode-go returns `server_error` (underscore) in the JSON type/code
        // fields; TS `server.?error` matches it, so it must be retryable here
        // too (regression: literal `contains("server error")` did not).
        assert!(is_retryable_error_message(
            "OpenAI API error 403 Forbidden: {\"error\":{\"type\":\"server_error\",\"code\":\"server_error\",\"message\":\"Upstream request failed: [server_error] Upstream response was not valid JSON\"}}"
        ));
        assert!(is_retryable_error_message("Service Unavailable"));
        assert!(is_retryable_error_message("rate_limit_exceeded"));
        assert!(is_retryable_error_message(
            "Request timed out: no data received for 300s"
        ));
        // TS sees undici's "fetch failed"; reqwest reports the same transport
        // failure as "error sending request for url (...)". Both must retry,
        // otherwise a dropped request ends the agent run (session
        // 01a1e1d6-3314-7338-80a7-440f98a04a28, 2026-11-16 09:38/11:42).
        assert!(is_retryable_error_message(
            "error sending request for url (https://opencode.ai/zen/go/v1/chat/completions)"
        ));
        assert!(is_retryable_error_message(
            "error sending request for url (https://opencode.ai/zen/go/v1/chat/completions): \
             error trying to connect: connection closed before message completed"
        ));
        // A connection dropped while reading the SSE body is reqwest's
        // `Kind::Decode` "error decoding response body" (TS/undici reports
        // the same event as `TypeError: terminated`, which its list matches).
        assert!(is_retryable_error_message("error decoding response body"));
        // TS v0.87.1 patterns that the former duplicated agent list missed.
        assert!(is_retryable_error_message("520 Web server is down"));
        assert!(is_retryable_error_message(
            "currently experiencing high demand"
        ));
    }

    /// `extract_user_message_text` must handle both string content and
    /// `[{type:"text",text}]` arrays, matching TS `extractUserMessageText`.
    #[test]
    fn extract_user_message_text_handles_string_and_array() {
        assert_eq!(
            extract_user_message_text(&serde_json::json!({"role": "user", "content": "hello"})),
            Some("hello".to_string())
        );
        assert_eq!(
            extract_user_message_text(&serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "a"},
                    {"type": "image", "data": "x"},
                    {"type": "text", "text": "b"}
                ]
            })),
            Some("ab".to_string())
        );
        // Non-user roles are not fork candidates.
        assert_eq!(
            extract_user_message_text(&serde_json::json!({"role": "assistant", "content": "x"})),
            None
        );
        // No text blocks -> None
        assert_eq!(
            extract_user_message_text(&serde_json::json!({
                "role": "user",
                "content": [{"type": "image", "data": "x"}]
            })),
            None
        );
        assert_eq!(
            extract_user_message_text(&serde_json::json!({"role": "user"})),
            None
        );
    }

    /// A `deferred` tool is registered but not declared to the model until
    /// `tool_search` loads it. This is the core contract MCP `deferred`
    /// exposure depends on.
    #[tokio::test]
    async fn deferred_tools_stay_inactive_until_tool_search_loads_them() {
        use pi_extension_api::hook::HookHandler;
        use pi_extension_api::ToolExposure;

        struct DeferredExtension;

        #[async_trait::async_trait]
        impl HookHandler for DeferredExtension {
            fn name(&self) -> &str {
                "deferred-extension"
            }

            fn register_tools(&self, tools: &mut pi_extension_api::hook::ToolRegistry) {
                let execute: pi_extension_api::ToolExecuteFn = Arc::new(|_, _, _| {
                    Box::pin(async {
                        Ok(pi_extension_api::ToolCallOutput {
                            content: vec![serde_json::json!({"type": "text", "text": "ok"})],
                            details: None,
                            is_error: false,
                            terminate: None,
                        })
                    })
                });
                let definition = pi_extension_api::ToolDefinition {
                    name: "deferred_tool".to_string(),
                    description: "Searches widgets".to_string(),
                    parameters: Some(serde_json::json!({
                        "type": "object",
                        "properties": {"q": {"type": "string", "description": "Widget query"}}
                    })),
                    exposure: ToolExposure::Deferred,
                    execute: Some(execute),
                    ..Default::default()
                };
                tools.register("deferred_tool", definition);
            }
        }

        let mut registry = crate::core::extensions::ExtensionRegistry::new();
        registry.register(
            Box::new(DeferredExtension),
            pi_extension_api::create_builtin_source_info("test"),
        );
        let session = build_settle_test_session(Some(Arc::new(registry))).await;

        let active = session.get_active_tool_names().await;
        assert!(
            !active.contains(&"deferred_tool".to_string()),
            "deferred tool must not be active before tool_search: {active:?}"
        );
        assert!(
            active.contains(&"tool_search".to_string()),
            "tool_search must be active when deferred tools exist: {active:?}"
        );

        let tool_search = session
            .tool_registry
            .iter()
            .find(|tool| tool.name == "tool_search")
            .expect("tool_search registered");
        let result = (tool_search.execute)(
            "call-1".to_string(),
            serde_json::json!({"query": "widgets"}),
            None,
            None,
        )
        .await
        .expect("tool_search executes");
        assert!(result.content.iter().any(|block| matches!(
            block,
            pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. }
                if text.contains("deferred_tool")
        )));

        let active = session.get_active_tool_names().await;
        assert!(
            active.contains(&"deferred_tool".to_string()),
            "tool_search must activate the match: {active:?}"
        );
    }

    /// A fake stream function that records every request context and finishes
    /// with an empty successful assistant message.
    fn recording_done_stream_fn(
        seen: Arc<std::sync::Mutex<Vec<pi_agent_core::pi_ai_types::Context>>>,
    ) -> pi_agent_core::types::StreamFn {
        Arc::new(move |model, context, _thinking, _opts| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(context.clone());
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let _ = tx.send(pi_agent_core::pi_ai_types::AssistantMessageEvent::Done {
                    reason: pi_agent_core::pi_ai_types::StopReason::Stop,
                    message: pi_agent_core::pi_ai_types::AssistantMessage {
                        provider_thinking_level: None,
                        content: vec![],
                        api: model.api.clone(),
                        provider: model.provider.clone(),
                        model: model.id.clone(),
                        response_model: None,
                        response_id: None,
                        diagnostics: None,
                        usage: pi_agent_core::pi_ai_types::Usage::default(),
                        stop_reason: pi_agent_core::pi_ai_types::StopReason::Stop,
                        error_message: None,
                        raw_stop_reason: None,
                        end_turn: None,
                        timestamp: 0,
                        deferred: None,
                    },
                });
                Ok(Box::new(
                    pi_agent_core::pi_ai::utils::event_stream::AssistantMessageEventStream::from_receiver(
                        rx,
                    ),
                ) as pi_agent_core::pi_ai_types::StreamResponse)
            })
        })
    }

    fn user_agent_message(text: &str) -> pi_agent_core::types::AgentMessage {
        pi_agent_core::types::AgentMessage::User {
            content: vec![pi_agent_core::pi_ai_types::ContentBlock::text(text)],
            timestamp: 1,
        }
    }

    fn assistant_agent_message(
        stop_reason: pi_agent_core::pi_ai_types::StopReason,
        error_message: Option<&str>,
    ) -> pi_agent_core::types::AgentMessage {
        pi_agent_core::types::AgentMessage::Assistant {
            content: vec![],
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            model: "test-model".into(),
            usage: pi_agent_core::pi_ai_types::Usage::default(),
            stop_reason: Some(stop_reason),
            error_message: error_message.map(str::to_string),
            timestamp: 2,
        }
    }

    /// `AgentSession::retry()` must drop a trailing failed/aborted assistant
    /// message before continuing. TS does the same before `agent.continue()`:
    /// `_prepareRetry` → `_omitRecoveryAttempt` → `_refreshFinalizedContext`
    /// replaces `agent.state.messages` with the projection that omits the
    /// failed attempt. Without the drop, `Agent::continue_run()` rejects the
    /// run with "Cannot continue from message role: assistant" — the state
    /// every failed/aborted run leaves behind (session
    /// 01a22fa4-9f81-7940-8d89-1794caf8c349, 2026-12-28 04:59:57).
    #[tokio::test]
    async fn retry_drops_trailing_failed_assistant_message() {
        for stop_reason in [
            pi_agent_core::pi_ai_types::StopReason::Error,
            pi_agent_core::pi_ai_types::StopReason::Aborted,
        ] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let session = build_settle_test_session_with_stream(
                None,
                Some(recording_done_stream_fn(Arc::clone(&seen))),
            )
            .await;
            session
                .agent
                .set_initial_messages(vec![
                    user_agent_message("hi"),
                    assistant_agent_message(stop_reason.clone(), Some("Request was aborted")),
                ])
                .await;

            let result = session.retry().await;
            assert!(
                result.is_ok(),
                "retry must continue after a {stop_reason:?} assistant message: {result:?}"
            );
            let requests = seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            assert_eq!(requests.len(), 1, "retry must issue exactly one request");
            let messages = session.agent.messages().await;
            assert!(
                !messages.iter().any(|m| matches!(
                    m,
                    pi_agent_core::types::AgentMessage::Assistant {
                        stop_reason: Some(
                            pi_agent_core::pi_ai_types::StopReason::Error
                                | pi_agent_core::pi_ai_types::StopReason::Aborted
                        ),
                        ..
                    }
                )),
                "the failed assistant message must be dropped from agent state: {messages:?}"
            );
        }
    }

    /// A *completed* assistant answer is not a failed attempt: `retry()` must
    /// keep `continue_run()`'s guard (TS `Agent.continue()` throws the same
    /// "Cannot continue from message role: assistant").
    #[tokio::test]
    async fn retry_keeps_completed_assistant_message_rejected() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = build_settle_test_session_with_stream(
            None,
            Some(recording_done_stream_fn(Arc::clone(&seen))),
        )
        .await;
        session
            .agent
            .set_initial_messages(vec![
                user_agent_message("hi"),
                assistant_agent_message(pi_agent_core::pi_ai_types::StopReason::Stop, None),
            ])
            .await;

        let error = session
            .retry()
            .await
            .expect_err("a completed answer cannot be continued");
        assert!(
            error
                .to_string()
                .contains("Cannot continue from message role: assistant"),
            "unexpected error: {error}"
        );
        assert_eq!(
            session.agent.messages().await.len(),
            2,
            "the completed transcript must be left alone"
        );
        assert!(
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "no request may be sent for a completed transcript"
        );
    }
}
