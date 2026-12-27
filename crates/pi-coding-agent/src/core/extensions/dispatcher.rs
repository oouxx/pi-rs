//! Event dispatch for Rust native extensions.
//!
//! Routes `AgentEvent`/hook contexts to the `ExtensionRegistry`'s `HookRunner`.
//! Replaces the old ExtensionEvent enum-based dispatch.

use pi_agent_core::pi_ai_types::ContentBlock;
use pi_agent_core::types::{
    AfterToolCallContext, AfterToolCallResult, AgentMessage, BeforeToolCallContext,
    BeforeToolCallResult,
};

use super::api::{ExtensionContext, ExtensionRegistry, HookResult, ToolCallOutput};

// ============================================================================
// Parameter structs (to keep function signatures ≤ 3 params per spec)
// ============================================================================

/// Parameters for `dispatch_session_compact`.
pub struct DispatchSessionCompactParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub summary: &'a str,
    pub tokens_before: u64,
    pub ext_ctx: &'a ExtensionContext,
}

/// Parameters for `dispatch_before_agent_start`.
pub struct DispatchBeforeAgentStartParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub system_prompt: &'a str,
    pub messages: &'a [AgentMessage],
    pub images: Option<&'a [ContentBlock]>,
    pub system_prompt_options: Option<serde_json::Value>,
    pub ext_ctx: &'a ExtensionContext,
}

/// Parameters for `dispatch_tool_call`.
pub struct DispatchToolCallParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub ctx: &'a BeforeToolCallContext,
    pub ext_ctx: &'a ExtensionContext,
    /// 本轮 run 的 abort 信号（`true` = 已中止）。转发给每个
    /// `before_tool_call` handler，使阻塞等待人工审批的 hook 能被
    /// Stop 直接唤醒。
    pub signal: Option<tokio::sync::watch::Receiver<bool>>,
}

/// Parameters for `dispatch_input`.
pub struct DispatchInputParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub text: &'a str,
    pub source: &'a str,
    pub images: Option<&'a [ContentBlock]>,
    pub streaming_behavior: Option<&'a str>,
    pub ext_ctx: &'a ExtensionContext,
}

/// Parameters for `dispatch_model_select`.
pub struct DispatchModelSelectParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub model: &'a str,
    pub previous_model: Option<&'a str>,
    /// "set" | "cycle" | "restore", matching TS `model_select` source.
    pub source: &'a str,
    pub ext_ctx: &'a ExtensionContext,
}

/// Parameters for `dispatch_thinking_level_select`.
pub struct DispatchThinkingLevelSelectParams<'a> {
    pub registry: &'a ExtensionRegistry,
    pub level: &'a str,
    pub previous_level: &'a str,
    pub ext_ctx: &'a ExtensionContext,
}

// ============================================================================
// InputEventResult
// ============================================================================

/// Result from dispatching an input event.
pub enum InputEventResult {
    /// Input was handled by an extension (e.g., a command).
    Handled,
    /// Input was not handled; continue with the original or modified text.
    Continue {
        text: String,
        images: Option<Vec<ContentBlock>>,
    },
}

// ============================================================================
// tool_call (before_tool_call) — block short-circuit
// ============================================================================

/// Build the `tool_call` event payload from a `BeforeToolCallContext`.
pub fn tool_call_payload(ctx: &BeforeToolCallContext) -> serde_json::Value {
    serde_json::json!({
        "type": "tool_call",
        "toolCallId": ctx.tool_call.id,
        "toolName": ctx.tool_call.name,
        "input": ctx.args,
    })
}

/// Dispatch `tool_call` event to extensions via HookRunner.
///
/// Returns `Some(BeforeToolCallResult)` when an extension blocks the call
/// or modifies the arguments.
pub async fn dispatch_tool_call(
    params: DispatchToolCallParams<'_>,
) -> Option<BeforeToolCallResult> {
    let DispatchToolCallParams {
        registry,
        ctx,
        ext_ctx,
        signal,
    } = params;
    let result = registry
        .hook_runner()
        .run_before_tool_call(
            ctx.tool_call.name.clone(),
            ctx.args.clone(),
            ext_ctx,
            signal,
        )
        .await;
    match result {
        crate::core::extensions::HookResult::Cancel(reason) => Some(BeforeToolCallResult {
            block: true,
            reason: Some(reason),
            modified_args: None,
            terminate: None,
        }),
        crate::core::extensions::HookResult::Blocked(block) => Some(BeforeToolCallResult {
            block: true,
            reason: Some(block.reason),
            modified_args: None,
            // `terminate: true` only when the hook asked for it; `false` stays
            // `None` so the batch rule (`all(terminate == Some(true))`) is
            // unaffected by ordinary blocks.
            terminate: block.terminate.then_some(true),
        }),
        crate::core::extensions::HookResult::Continue((_name, args)) => {
            // Check if args were modified by the hook chain
            if args != ctx.args {
                Some(BeforeToolCallResult {
                    block: false,
                    reason: None,
                    modified_args: Some(args),
                    terminate: None,
                })
            } else {
                None
            }
        }
    }
}

// ============================================================================
// tool_result (after_tool_call) — field merge
// ============================================================================

/// Build the `tool_result` hook event from an `AfterToolCallContext`
/// (TS `ToolResultEvent`: `toolCallId` / `input` / `usage` included so a
/// handler can correlate the call and rewrite the tool's own usage).
pub fn tool_result_hook_event(
    ctx: &AfterToolCallContext,
) -> pi_extension_api::hook::ToolResultHookEvent {
    pi_extension_api::hook::ToolResultHookEvent {
        tool_call_id: ctx.tool_call.id.clone(),
        tool_name: ctx.tool_call.name.clone(),
        input: ctx.args.clone(),
        content: ctx
            .result
            .content
            .iter()
            .map(|c| serde_json::to_value(c).unwrap_or_default())
            .collect(),
        details: Some(ctx.result.details.clone()),
        is_error: ctx.is_error,
        usage: ctx
            .result
            .usage
            .as_ref()
            .and_then(|u| serde_json::to_value(u).ok()),
    }
}

/// Build the `tool_result` event payload from an `AfterToolCallContext`.
pub fn tool_result_payload(ctx: &AfterToolCallContext) -> serde_json::Value {
    let event = tool_result_hook_event(ctx);
    serde_json::json!({
        "type": "tool_result",
        "toolCallId": event.tool_call_id,
        "toolName": event.tool_name,
        "input": event.input,
        "content": event.content,
        "details": event.details,
        "isError": event.is_error,
        "usage": event.usage,
    })
}

/// Dispatch `tool_result` event to extensions via HookRunner.
///
/// Returns `Some(AfterToolCallResult)` when an extension modifies the result.
pub async fn dispatch_tool_result(
    registry: &ExtensionRegistry,
    ctx: &AfterToolCallContext,
    ext_ctx: &ExtensionContext,
) -> Option<AfterToolCallResult> {
    let event = tool_result_hook_event(ctx);
    // First fire the void hook (notification)
    registry
        .hook_runner()
        .run_after_tool_call(&event, ext_ctx)
        .await;
    // Then run the modifying hook: extensions may replace content, details,
    // isError, and the tool's own usage (TS `ToolResultEventResult`).
    let result = registry
        .hook_runner()
        .run_on_tool_result(event.clone(), ext_ctx)
        .await;
    match result {
        HookResult::Continue(patched) => {
            if patched == event {
                return None;
            }
            let content = crate::core::tools::tool_definition_wrapper::content_blocks_from_values(
                patched.content,
            );
            let usage = patched.usage.and_then(|u| serde_json::from_value(u).ok());
            Some(AfterToolCallResult {
                content: Some(content),
                details: patched.details,
                is_error: Some(patched.is_error),
                terminate: None,
                usage,
                structured_content: None,
            })
        }
        HookResult::Cancel(_) | HookResult::Blocked(_) => None,
    }
}

// ============================================================================
// context — fire-and-forget
// ============================================================================

/// Dispatch `context` event to extensions via HookRunner.
///
/// Returns the (possibly modified) messages, or the original messages if
/// no extension modified them.
pub async fn dispatch_context(
    registry: &ExtensionRegistry,
    messages: &[serde_json::Value],
    ext_ctx: &ExtensionContext,
) -> Vec<serde_json::Value> {
    let result = registry
        .hook_runner()
        .run_on_context(messages.to_vec(), ext_ctx)
        .await;
    match result {
        HookResult::Continue(m) => m,
        HookResult::Cancel(_) | HookResult::Blocked(_) => messages.to_vec(),
    }
}

/// Dispatch the `context_with_system` phase, which runs after `context`
/// handlers on the full transcript (TS `emitContext`'s second phase). Returns
/// the messages to send plus the name of a handler that dropped the leading
/// system message, when one did.
pub async fn dispatch_context_with_system(
    registry: &ExtensionRegistry,
    messages: Vec<serde_json::Value>,
    ext_ctx: &ExtensionContext,
) -> (Vec<serde_json::Value>, Option<String>) {
    registry
        .hook_runner()
        .run_context_with_system(messages, ext_ctx)
        .await
}

// ============================================================================
// message_end — modifying
// ============================================================================

/// Dispatch `message_end` event to extensions via HookRunner.
///
/// Returns `Some(Value)` when an extension modifies the message,
/// or `None` when no extension modifies it.
pub async fn dispatch_message_end(
    registry: &ExtensionRegistry,
    message: &serde_json::Value,
    ext_ctx: &ExtensionContext,
) -> Option<serde_json::Value> {
    let result = registry
        .hook_runner()
        .run_on_message_end(message.clone(), ext_ctx)
        .await;
    match result {
        HookResult::Continue(m) => {
            if &m != message {
                Some(m)
            } else {
                None
            }
        }
        HookResult::Cancel(_) | HookResult::Blocked(_) => None,
    }
}

// ============================================================================
// before_provider_request — modifying
// ============================================================================

/// Dispatch `before_provider_request` event to extensions via HookRunner.
///
/// Returns `Some(Value)` with the (possibly modified) payload, or `None` if cancelled.
pub async fn dispatch_before_provider_request(
    registry: &ExtensionRegistry,
    payload: serde_json::Value,
    ext_ctx: &ExtensionContext,
) -> Option<serde_json::Value> {
    let result = registry
        .hook_runner()
        .run_before_provider_request(payload, ext_ctx)
        .await;
    match result {
        HookResult::Continue(modified) => Some(modified),
        HookResult::Cancel(_) | HookResult::Blocked(_) => None,
    }
}

// ============================================================================
// session_start — fire-and-forget
// ============================================================================

/// Dispatch `session_start` event to extensions via HookRunner.
pub async fn dispatch_session_start(
    registry: &ExtensionRegistry,
    reason: &str,
    ext_ctx: &ExtensionContext,
    previous_session_file: Option<&str>,
) {
    registry
        .hook_runner()
        .fire_session_start(reason, previous_session_file, Some(ext_ctx))
        .await;
}

// ============================================================================
// session_shutdown — fire-and-forget
// ============================================================================

/// Dispatch `session_shutdown` event to extensions via HookRunner.
pub async fn dispatch_session_shutdown(
    registry: &ExtensionRegistry,
    reason: &str,
    target_session_file: Option<&str>,
    ext_ctx: &ExtensionContext,
) {
    registry
        .hook_runner()
        .fire_session_shutdown(reason, target_session_file, Some(ext_ctx))
        .await;
}

// ============================================================================
// session_before_compact — modifying
// ============================================================================

/// Dispatch `session_before_compact` event to extensions via HookRunner.
///
/// Returns `Err(reason)` when a handler cancelled the compaction, and
/// `Ok(Some(result))` when a handler supplied the compaction content
/// (TS `SessionBeforeCompactResult.compaction`, `fromExtension: true`).
pub async fn dispatch_session_before_compact(
    registry: &ExtensionRegistry,
    event: &pi_extension_api::SessionBeforeCompactEvent,
    ext_ctx: &ExtensionContext,
) -> Result<Option<pi_extension_api::SessionBeforeCompactResult>, String> {
    match registry
        .hook_runner()
        .run_before_session_compact(event, ext_ctx)
        .await
    {
        pi_extension_api::HookResult::Continue(result) => {
            if result.cancel {
                Err("Compaction cancelled by extension".to_string())
            } else if result.compaction.is_some() {
                Ok(Some(result))
            } else {
                Ok(None)
            }
        }
        pi_extension_api::HookResult::Cancel(reason) => Err(reason),
        pi_extension_api::HookResult::Blocked(block) => Err(block.reason),
    }
}

// ============================================================================
// session_compact — fire-and-forget
// ============================================================================

/// Dispatch `session_compact` event to extensions via HookRunner.
pub async fn dispatch_session_compact(params: DispatchSessionCompactParams<'_>) {
    params
        .registry
        .hook_runner()
        .fire_compact(params.summary, params.tokens_before, Some(params.ext_ctx))
        .await;
}

// ============================================================================
// session_before_switch — modifying
// ============================================================================

/// Dispatch `session_before_switch` event to extensions via HookRunner.
/// Returns `true` if the operation was cancelled by an extension.
pub async fn dispatch_session_before_switch(
    registry: &ExtensionRegistry,
    reason: &str,
    target_session_file: Option<&str>,
    ext_ctx: &ExtensionContext,
) -> bool {
    let result = registry
        .hook_runner()
        .run_before_session_switch(
            reason.to_string(),
            target_session_file.map(str::to_string),
            ext_ctx,
        )
        .await;
    result.is_cancel()
}

// ============================================================================
// session_before_fork — modifying
// ============================================================================

/// Dispatch `session_before_fork` event to extensions via HookRunner.
/// Returns `true` if the operation was cancelled by an extension.
pub async fn dispatch_session_before_fork(
    registry: &ExtensionRegistry,
    entry_id: &str,
    position: &str,
    ext_ctx: &ExtensionContext,
) -> bool {
    let result = registry
        .hook_runner()
        .run_before_session_fork(entry_id.to_string(), position.to_string(), ext_ctx)
        .await;
    result.is_cancel()
}

// ============================================================================
// session_before_tree — modifying
// ============================================================================

/// Dispatch `session_before_tree` event to extensions via HookRunner.
/// Returns `true` if the operation was cancelled by an extension.
pub async fn dispatch_session_before_tree(
    registry: &ExtensionRegistry,
    target_id: &str,
    ext_ctx: &ExtensionContext,
) -> bool {
    let result = registry
        .hook_runner()
        .run_before_session_tree(target_id, ext_ctx)
        .await;
    result.is_cancel()
}

// ============================================================================
// session_info_changed — fire-and-forget
// ============================================================================

/// Dispatch `session_info_changed` event to extensions via HookRunner.
pub async fn dispatch_session_info_changed(
    registry: &ExtensionRegistry,
    name: Option<&str>,
    ext_ctx: &ExtensionContext,
) {
    registry
        .hook_runner()
        .fire_session_info_changed(name, Some(ext_ctx))
        .await;
}

// ============================================================================
// before_agent_start — modifying
// ============================================================================

/// Result from dispatching a before_agent_start event.
pub struct BeforeAgentStartResult {
    /// Whether the agent start was cancelled by an extension.
    pub cancelled: bool,
    /// The (possibly modified) system prompt.
    pub system_prompt: String,
    /// Optional messages added by extensions (e.g., custom messages to prepend).
    pub messages: Option<Vec<AgentMessage>>,
}

/// Dispatch `before_agent_start` event to extensions via HookRunner.
///
/// Returns a `BeforeAgentStartResult` indicating whether the agent start was
/// cancelled and the (possibly modified) system prompt.
pub async fn dispatch_before_agent_start(
    params: DispatchBeforeAgentStartParams<'_>,
) -> BeforeAgentStartResult {
    let prompt = params
        .messages
        .first()
        .and_then(|m| {
            if let AgentMessage::User { content, .. } = m {
                content.first().and_then(|b| {
                    if let ContentBlock::Text { text, .. } = b {
                        Some(text.clone())
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        })
        .unwrap_or_default();

    // Convert images to Value for the hook system
    let images_value: Option<Vec<serde_json::Value>> = params.images.map(|imgs| {
        imgs.iter()
            .map(|img| serde_json::to_value(img).unwrap_or_default())
            .collect()
    });

    let result = params
        .registry
        .hook_runner()
        .run_before_agent_start(
            prompt,
            images_value,
            params.system_prompt.to_string(),
            params.system_prompt_options.clone(),
            params.ext_ctx,
        )
        .await;
    match result {
        HookResult::Cancel(_) | HookResult::Blocked(_) => BeforeAgentStartResult {
            cancelled: true,
            system_prompt: params.system_prompt.to_string(),
            messages: None,
        },
        HookResult::Continue((_prompt, system_prompt, messages)) => {
            // Deserialize messages from Value to AgentMessage
            let msgs: Option<Vec<AgentMessage>> = messages.map(|msgs| {
                msgs.into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect()
            });
            BeforeAgentStartResult {
                cancelled: false,
                system_prompt,
                messages: msgs,
            }
        }
    }
}

// ============================================================================
// input — modifying
// ============================================================================

/// Dispatch `input` event to extensions via HookRunner.
///
/// Returns `InputEventResult::Handled` if an extension handled the input,
/// or `InputEventResult::Continue { text }` with the (possibly modified) text.
pub async fn dispatch_input(params: DispatchInputParams<'_>) -> InputEventResult {
    // Convert images to Value for the hook system
    let images_value: Option<Vec<serde_json::Value>> = params.images.map(|imgs| {
        imgs.iter()
            .map(|img| serde_json::to_value(img).unwrap_or_default())
            .collect()
    });

    let result = params
        .registry
        .hook_runner()
        .run_on_input(
            params.text.to_string(),
            images_value,
            params.source.to_string(),
            params.streaming_behavior.map(|s| s.to_string()),
            params.ext_ctx,
        )
        .await;
    match result {
        crate::core::extensions::HookResult::Continue((text, images)) => {
            // Convert Value images back to ContentBlock (matching TS input
            // transform which can modify images).
            let images = images.map(|imgs| {
                imgs.into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect()
            });
            InputEventResult::Continue { text, images }
        }
        crate::core::extensions::HookResult::Cancel(_)
        | crate::core::extensions::HookResult::Blocked(_) => InputEventResult::Handled,
    }
}

// ============================================================================
// model_select — fire-and-forget
// ============================================================================

/// Dispatch `model_select` event to extensions via HookRunner.
pub async fn dispatch_model_select(params: DispatchModelSelectParams<'_>) {
    params
        .registry
        .hook_runner()
        .fire_model_select(
            params.model,
            params.previous_model,
            params.source,
            Some(params.ext_ctx),
        )
        .await;
}

// ============================================================================
// thinking_level_select — fire-and-forget
// ============================================================================

/// Dispatch `thinking_level_select` event to extensions via HookRunner.
pub async fn dispatch_thinking_level_select(params: DispatchThinkingLevelSelectParams<'_>) {
    params
        .registry
        .hook_runner()
        .fire_thinking_level_select(params.level, params.previous_level, Some(params.ext_ctx))
        .await;
}
// ============================================================================
// user_bash — fire-and-forget
// ============================================================================

/// Dispatch `user_bash` event to extensions via HookRunner.
pub async fn dispatch_user_bash(
    registry: &ExtensionRegistry,
    command: &str,
    cwd: &str,
    ext_ctx: &ExtensionContext,
) -> Option<crate::core::extensions::UserBashResult> {
    registry
        .hook_runner()
        .fire_user_bash(command, cwd, Some(ext_ctx))
        .await
}

// ============================================================================
// project_trust — fire-and-forget
// ============================================================================

/// Dispatch `project_trust` event to extensions via HookRunner.
pub async fn dispatch_project_trust(
    registry: &ExtensionRegistry,
    cwd: &str,
    ext_ctx: &ExtensionContext,
) -> Option<crate::core::extensions::ProjectTrustResult> {
    registry
        .hook_runner()
        .fire_project_trust(cwd, Some(ext_ctx))
        .await
}

// ============================================================================
// resources_discover — fire-and-forget
// ============================================================================

/// Dispatch `resources_discover` event to extensions via HookRunner.
pub async fn dispatch_resources_discover(
    registry: &ExtensionRegistry,
    cwd: &str,
    reason: &str,
    ext_ctx: &ExtensionContext,
) -> crate::core::extensions::ResourcesDiscoverResult {
    registry
        .hook_runner()
        .fire_resources_discover(cwd, reason, Some(ext_ctx))
        .await
}

// ============================================================================
// before_provider_headers — modifying
// ============================================================================

use std::collections::HashMap;

/// Dispatch `before_provider_headers` event to extensions via HookRunner.
///
/// Returns the (possibly modified) headers.
pub async fn dispatch_before_provider_headers(
    registry: &ExtensionRegistry,
    headers: HashMap<String, String>,
    ext_ctx: &ExtensionContext,
) -> HashMap<String, String> {
    let result = registry
        .hook_runner()
        .run_before_provider_headers(headers, ext_ctx)
        .await;
    match result {
        HookResult::Continue(h) => h,
        HookResult::Cancel(_) | HookResult::Blocked(_) => HashMap::new(),
    }
}

// ============================================================================
// after_provider_response — modifying
// ============================================================================

/// Dispatch `after_provider_response` event to extensions via HookRunner.
pub async fn dispatch_after_provider_response(
    registry: &ExtensionRegistry,
    status: u16,
    headers: HashMap<String, String>,
    ext_ctx: &ExtensionContext,
) {
    let _ = registry
        .hook_runner()
        .run_after_provider_response(status, headers, ext_ctx)
        .await;
}

// ============================================================================
// Extension tool execution dispatch
// ============================================================================

/// Dispatch a tool call to extension `handle_tool_call` handlers.
///
/// Each extension's `handle_tool_call()` is tried in registration order;
/// the first one that returns `Some(ToolCallOutput)` wins.
/// Returns `None` when no extension handles the tool.
///
/// `invocation` carries the tool call id, the abort signal and the
/// `onUpdate` channel (TS `execute(toolCallId, params, signal, onUpdate, ctx)`).
pub async fn dispatch_handle_tool_call(
    registry: &ExtensionRegistry,
    tool_name: &str,
    params: serde_json::Value,
    ext_ctx: &ExtensionContext,
    invocation: &pi_extension_api::ToolInvocation,
) -> Option<ToolCallOutput> {
    registry
        .hook_runner()
        .dispatch_tool_call(tool_name, params, ext_ctx, invocation)
        .await
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use pi_agent_core::types::{AgentToolCall, BeforeToolCallContext};

    #[test]
    fn test_tool_call_payload_structure() {
        let ctx = BeforeToolCallContext {
            assistant_message: AgentMessage::User {
                content: vec![],
                timestamp: 0,
            },
            tool_call: AgentToolCall {
                id: "call_123".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "/tmp/test.txt"}),
            },
            args: serde_json::json!({"path": "/tmp/test.txt"}),
            context: std::sync::Arc::new(pi_agent_core::types::AgentContext {
                system_prompt: String::new(),
                messages: vec![],
                tools: None,
            }),
        };

        let payload = tool_call_payload(&ctx);

        assert_eq!(payload["type"], "tool_call");
        assert_eq!(payload["toolCallId"], "call_123");
        assert_eq!(payload["toolName"], "read");
        assert_eq!(payload["input"]["path"], "/tmp/test.txt");
    }
}
