//! pi-messages API implementation (match TS `api/pi-messages.ts`).
//!
//! Streams pi's own message protocol directly to a backend: the request is a
//! single POST of `{ model, context, options }` to `<baseUrl>/messages`; the
//! response is an SSE stream of serialized assistant-message events plus a
//! terminal `done`/`error` event. This is the wire protocol spoken by the
//! Radius gateway, but any backend implementing it can be used, e.g. via a
//! models.json custom provider with `"api": "pi-messages"`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::Value;

use crate::types::{
    AssistantMessage, AssistantMessageDiagnostic, AssistantMessageEvent, CacheRetention,
    ContentBlock, Context, Model, SimpleStreamOptions, StopReason, StreamOptions, ToolCall, Usage,
};
use crate::utils::diagnostics::{
    append_assistant_message_diagnostic, create_assistant_message_diagnostic,
};
use crate::utils::event_stream::AssistantMessageEventStream;

// ============================================================================
// Event types (match TS `PiMessagesEvent`)
// ============================================================================

/// Impact summary of a server-side message rewrite (e.g. a gateway policy).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiMessagesRewriteImpact {
    pub policy_id: String,
    pub policy_version: u32,
    pub changed: bool,
    pub token_count_change: i64,
    pub message_count_change: i64,
    pub system_prompt_changed: bool,
}

/// Serialized assistant-message event as sent by a pi-messages backend.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiMessagesEvent {
    Start,
    TextStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    TextDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    TextEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        #[serde(rename = "contentSignature")]
        content_signature: Option<String>,
    },
    ThinkingStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    ThinkingDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        #[serde(rename = "contentSignature")]
        content_signature: Option<String>,
        redacted: Option<bool>,
    },
    ToolcallStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    ToolcallDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    ToolcallEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "toolCall")]
        tool_call: ToolCall,
    },
    Done {
        reason: String,
        usage: Usage,
        #[serde(rename = "responseId")]
        response_id: Option<String>,
        #[serde(rename = "providerThinkingLevel")]
        provider_thinking_level: Option<String>,
        rewrite: Option<PiMessagesRewriteImpact>,
    },
    Error {
        reason: String,
        usage: Usage,
        #[serde(rename = "errorMessage")]
        error_message: Option<String>,
        #[serde(rename = "responseId")]
        response_id: Option<String>,
        #[serde(rename = "providerThinkingLevel")]
        provider_thinking_level: Option<String>,
        rewrite: Option<PiMessagesRewriteImpact>,
    },
}

fn reason_to_stop_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::Stop,
        "length" => StopReason::Length,
        "toolUse" => StopReason::ToolUse,
        "aborted" => StopReason::Aborted,
        _ => StopReason::Error,
    }
}

// ============================================================================
// Response error (match TS `PiMessagesResponseError`)
// ============================================================================

/// Error with structured diagnostic details for non-2xx pi-messages responses.
#[derive(Debug)]
pub struct PiMessagesResponseError {
    message: String,
    pub code: Option<String>,
    pub diagnostic_details: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Display for PiMessagesResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PiMessagesResponseError {}

// ============================================================================
// Event conversion (match TS `createEventConverter`)
// ============================================================================

/// Convert pi-messages events into pi-ai `AssistantMessageEvent`s, maintaining
/// the assembled `AssistantMessage` (partial) and per-tool JSON scratch buffers.
struct PiMessagesConverter {
    partial: crate::types::SharedPartial,
    tool_json: HashMap<usize, String>,
}

impl PiMessagesConverter {
    fn new(model: &Model) -> Self {
        Self {
            partial: crate::types::SharedPartial::new(AssistantMessage {
                provider_thinking_level: None,
                content: vec![],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Pending,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: chrono::Utc::now().timestamp_millis(),

                deferred: None,
            }),
            tool_json: HashMap::new(),
        }
    }

    fn append_rewrite_diagnostic(&mut self, rewrite: Option<&PiMessagesRewriteImpact>) {
        if let Some(rewrite) = rewrite {
            // Match TS `appendRewriteDiagnostic`:
            // { type: "pi_messages_rewrite", timestamp, details: { ...rewrite } }
            let details = serde_json::to_value(rewrite)
                .ok()
                .and_then(|v| v.as_object().cloned());
            append_assistant_message_diagnostic(
                &mut self.partial,
                AssistantMessageDiagnostic {
                    type_field: "pi_messages_rewrite".to_string(),
                    timestamp: chrono::Utc::now().timestamp_millis(),
                    error: None,
                    details,
                },
            );
        }
    }

    /// Assign a content block at `content_index`, extending the vec as needed
    /// (TS arrays auto-extend on index assignment).
    fn set_content_slot(&mut self, content_index: usize, block: ContentBlock) {
        if self.partial.content.len() <= content_index {
            self.partial
                .content
                .resize(content_index + 1, ContentBlock::text(""));
        }
        self.partial.content[content_index] = block;
    }

    fn convert(&mut self, event: PiMessagesEvent) -> AssistantMessageEvent {
        match event {
            PiMessagesEvent::Start => AssistantMessageEvent::Start {
                partial: self.partial.arc(),
            },
            PiMessagesEvent::TextStart { content_index } => {
                self.set_content_slot(content_index, ContentBlock::text(""));
                AssistantMessageEvent::TextStart {
                    content_index,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::TextDelta {
                content_index,
                delta,
            } => {
                if let Some(ContentBlock::Text { text, .. }) =
                    self.partial.content.get_mut(content_index)
                {
                    text.push_str(&delta);
                }
                AssistantMessageEvent::TextDelta {
                    content_index,
                    delta,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::TextEnd {
                content_index,
                content,
                content_signature,
            } => {
                if let Some(ContentBlock::Text {
                    text,
                    text_signature,
                    ..
                }) = self.partial.content.get_mut(content_index)
                {
                    *text = content.clone();
                    *text_signature = content_signature.clone();
                }
                AssistantMessageEvent::TextEnd {
                    content_index,
                    content,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ThinkingStart { content_index } => {
                self.set_content_slot(
                    content_index,
                    ContentBlock::Thinking {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                    },
                );
                AssistantMessageEvent::ThinkingStart {
                    content_index,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ThinkingDelta {
                content_index,
                delta,
            } => {
                if let Some(ContentBlock::Thinking { thinking, .. }) =
                    self.partial.content.get_mut(content_index)
                {
                    thinking.push_str(&delta);
                }
                AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ThinkingEnd {
                content_index,
                content,
                content_signature,
                redacted,
            } => {
                if let Some(ContentBlock::Thinking {
                    thinking,
                    thinking_signature,
                    redacted: r,
                    ..
                }) = self.partial.content.get_mut(content_index)
                {
                    *thinking = content.clone();
                    *thinking_signature = content_signature.clone();
                    *r = redacted;
                }
                AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ToolcallStart {
                content_index,
                id,
                tool_name,
            } => {
                self.set_content_slot(
                    content_index,
                    ContentBlock::ToolCall {
                        id: id.clone(),
                        name: tool_name.clone(),
                        arguments: serde_json::json!({}),
                        thought_signature: None,
                        namespace: None,
                    },
                );
                self.tool_json.insert(content_index, String::new());
                AssistantMessageEvent::ToolCallStart {
                    content_index,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ToolcallDelta {
                content_index,
                delta,
            } => {
                let json = format!(
                    "{}{}",
                    self.tool_json
                        .get(&content_index)
                        .cloned()
                        .unwrap_or_default(),
                    delta
                );
                self.tool_json.insert(content_index, json.clone());
                if let Some(ContentBlock::ToolCall { arguments, .. }) =
                    self.partial.content.get_mut(content_index)
                {
                    *arguments = crate::utils::json_parse::parse_streaming_json(Some(&json));
                }
                AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    delta,
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::ToolcallEnd {
                content_index,
                tool_call,
            } => {
                // Use the slot helper instead of indexing: a malformed stream
                // can carry an out-of-range `contentIndex`, and TS's
                // `Object.assign(partial.content[index]!, ...)` throws a
                // catchable TypeError there. Rust must not panic.
                self.set_content_slot(
                    content_index,
                    ContentBlock::ToolCall {
                        id: tool_call.id.clone(),
                        name: tool_call.name.clone(),
                        arguments: tool_call.arguments.clone(),
                        thought_signature: None,
                        namespace: None,
                    },
                );
                self.tool_json.remove(&content_index);
                AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call: ToolCall {
                        type_field: "toolCall".to_string(),
                        id: tool_call.id,
                        name: tool_call.name,
                        arguments: tool_call.arguments,
                        thought_signature: None,
                        namespace: None,
                    },
                    partial: self.partial.arc(),
                }
            }
            PiMessagesEvent::Done {
                reason,
                usage,
                response_id,
                provider_thinking_level,
                rewrite,
            } => {
                self.partial.stop_reason = reason_to_stop_reason(&reason);
                self.partial.usage = usage;
                self.partial.response_id = response_id;
                if let Some(level) = provider_thinking_level {
                    self.partial.provider_thinking_level = Some(level);
                }
                self.append_rewrite_diagnostic(rewrite.as_ref());
                AssistantMessageEvent::Done {
                    reason: self.partial.stop_reason.clone(),
                    message: self.partial.snapshot(),
                }
            }
            PiMessagesEvent::Error {
                reason,
                usage,
                error_message,
                response_id,
                provider_thinking_level,
                rewrite,
            } => {
                let stop_reason = reason_to_stop_reason(&reason);
                self.partial.stop_reason = stop_reason.clone();
                self.partial.usage = usage;
                self.partial.error_message = error_message;
                self.partial.response_id = response_id;
                if let Some(level) = provider_thinking_level {
                    self.partial.provider_thinking_level = Some(level);
                }
                self.append_rewrite_diagnostic(rewrite.as_ref());
                AssistantMessageEvent::Error {
                    reason: stop_reason,
                    error: self.partial.snapshot(),
                }
            }
        }
    }
}

// ============================================================================
// SSE parsing (match TS `readPiMessagesEvents` / `parsePiMessagesEvent`)
// ============================================================================

fn parse_pi_messages_event(raw: &str) -> Option<PiMessagesEvent> {
    let data = raw
        .lines()
        .find(|line| line.starts_with("data:"))
        .map(|line| line[5..].trim())?;
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}

#[cfg(test)]
fn read_pi_messages_events(body: &[u8]) -> Vec<PiMessagesEvent> {
    let text = String::from_utf8_lossy(body).replace("\r\n", "\n");
    let mut events = Vec::new();
    for chunk in text.split("\n\n") {
        if let Some(event) = parse_pi_messages_event(chunk) {
            events.push(event);
        }
    }
    events
}

/// Stream pi-messages events from a reqwest body stream, parsing incrementally
/// as chunks arrive (match TS `readPiMessagesEvents`). Emits events until a
/// terminal `done`/`error` arrives or the stream ends; returns whether a
/// terminal event was seen.
async fn read_pi_messages_events_stream(
    stream: impl futures::Stream<Item = Result<Vec<u8>, reqwest::Error>>,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
    converter: &mut PiMessagesConverter,
    signal: Option<tokio::sync::watch::Receiver<bool>>,
    idle_timeout: Option<std::time::Duration>,
) -> Result<bool, String> {
    use futures::StreamExt;

    let mut buffer = String::new();
    let mut terminal = false;
    futures::pin_mut!(stream);

    // Abort future: completes when the abort signal flips to true (matching TS
    // active abort). With no signal it never completes.
    let abort_fut = async {
        if let Some(mut rx) = signal.clone() {
            loop {
                if *rx.borrow() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(abort_fut);

    loop {
        let next = tokio::select! {
            res = crate::utils::idle::with_idle_timeout(stream.next(), idle_timeout) => match res {
                Ok(chunk) => chunk,
                Err(()) => {
                    // Idle timeout: no SSE data for `timeout_ms`. Emit a
                    // retryable error (message matches `timed? out`) and return
                    // it; the caller treats it like the abort case (the Error
                    // event was already emitted) so it is not double-reported.
                    let msg = idle_timeout
                        .map(crate::utils::idle::idle_timeout_message)
                        .unwrap_or_else(|| "Request timed out".to_string());
                    converter.partial.stop_reason = StopReason::Error;
                    converter.partial.error_message = Some(msg.clone());
                    let _ = tx.send(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: converter.partial.snapshot(),
                    });
                    return Err(msg);
                }
            },
            _ = &mut abort_fut => {
                converter.partial.stop_reason = StopReason::Aborted;
                converter.partial.error_message = Some("Request was aborted".to_string());
                let _ = tx.send(AssistantMessageEvent::Error {
                    reason: StopReason::Aborted,
                    error: converter.partial.snapshot(),
                });
                return Err("Request was aborted".into());
            }
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|e| e.to_string())?;
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        buffer = buffer.replace("\r\n", "\n");

        let mut split = buffer.find("\n\n");
        while let Some(idx) = split {
            let raw = buffer[..idx].to_string();
            buffer = buffer[idx + 2..].to_string();
            if let Some(event) = parse_pi_messages_event(&raw) {
                let converted = converter.convert(event);
                let is_terminal = matches!(
                    converted,
                    AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
                );
                let _ = tx.send(converted);
                if is_terminal {
                    terminal = true;
                    break;
                }
            }
            split = buffer.find("\n\n");
        }
        if terminal {
            break;
        }
    }

    // Flush any trailing un-terminated chunk.
    if !terminal && !buffer.trim().is_empty() {
        if let Some(event) = parse_pi_messages_event(buffer.trim()) {
            let converted = converter.convert(event);
            terminal = matches!(
                converted,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            );
            let _ = tx.send(converted);
        }
    }

    // If the stream ended but an abort was requested, mark the partial message
    // as aborted (matching TS `signal.aborted ? "aborted" : "error"`).
    if let Some(ref rx) = signal {
        if *rx.borrow() {
            converter.partial.stop_reason = StopReason::Aborted;
            converter.partial.error_message = Some("Request was aborted".to_string());
            let _ = tx.send(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: converter.partial.snapshot(),
            });
            return Err("Request was aborted".into());
        }
    }
    Ok(terminal)
}

// ============================================================================
// Error handling (match TS `parsePiMessagesErrorBody` / `formatPiMessagesResponseError`)
// ============================================================================

fn parse_pi_messages_error_body(body: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    if error.is_object() {
        Some(parsed)
    } else {
        None
    }
}

fn format_pi_messages_response_error(
    status: u16,
    status_text: &str,
    body: &str,
    error_body: Option<&Value>,
) -> String {
    let message = error_body
        .and_then(|b| b.get("error"))
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str);
    let code = error_body
        .and_then(|b| b.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str);
    let suffix = message.unwrap_or(body);
    let code_suffix = code.map(|c| format!(" ({c})")).unwrap_or_default();
    format!("{status} {status_text}: {suffix}{code_suffix}")
}

fn truncate_diagnostic_string(value: &str) -> String {
    use crate::utils::text::{truncate_utf16, utf16_len};
    // v0.87.1 measures `value.length` (UTF-16 code units) and slices at that
    // boundary. A byte slice panics whenever byte 8192 lands inside a
    // multi-byte character.
    const MAX_LENGTH: usize = 8192;
    if utf16_len(value) > MAX_LENGTH {
        format!("{}…", truncate_utf16(value, MAX_LENGTH))
    } else {
        value.to_string()
    }
}

/// Build a `PiMessagesResponseError` with structured diagnostic details
/// (match TS `createPiMessagesResponseError`).
fn create_pi_messages_response_error(
    model: &Model,
    url: &str,
    status: u16,
    status_text: &str,
    body: &str,
) -> PiMessagesResponseError {
    let error_body = parse_pi_messages_error_body(body);
    let code = error_body
        .as_ref()
        .and_then(|b| b.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut details = serde_json::Map::new();
    details.insert("version".into(), json!(1));
    details.insert("provider".into(), json!(model.provider));
    details.insert("model".into(), json!(model.id));
    details.insert("url".into(), json!(url));
    details.insert("status".into(), json!(status));
    details.insert("statusText".into(), json!(status_text));
    if let Some(eb) = error_body.as_ref() {
        if let Some(error) = eb.get("error") {
            details.insert("error".into(), error.clone());
        }
    } else {
        details.insert("body".into(), json!(truncate_diagnostic_string(body)));
    }
    details.insert(
        "timestampMs".into(),
        json!(chrono::Utc::now().timestamp_millis()),
    );
    PiMessagesResponseError {
        message: format_pi_messages_response_error(status, status_text, body, error_body.as_ref()),
        code,
        diagnostic_details: details,
    }
}

// ============================================================================
// Options
// ============================================================================

fn resolve_cache_retention(options: Option<&StreamOptions>) -> Option<String> {
    if let Some(CacheRetention::Long) = options.and_then(|o| o.cache_retention.as_ref()) {
        return Some("long".to_string());
    }
    if crate::env_api_keys::get_provider_env_value(
        "PI_CACHE_RETENTION",
        options.and_then(|o| o.env.as_ref()),
    )
    .as_deref()
        == Some("long")
    {
        return Some("long".to_string());
    }
    None
}

// ============================================================================
// Main streaming function
// ============================================================================

/// Stream a completion from a pi-messages backend.
#[must_use]
pub fn stream_pi_messages(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> AssistantMessageEventStream {
    stream_pi_messages_common(model.clone(), context.clone(), options.cloned())
}
/// Owned-context variant used by the agent loop.
#[must_use]
pub fn stream_pi_messages_owned(
    model: Model,
    context: Context,
    options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    stream_pi_messages_common(model, context, options)
}
fn stream_pi_messages_common(
    model: Model,
    context: Context,
    owned_options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    let api_key = owned_options
        .as_ref()
        .and_then(|o| o.api_key.clone())
        .or_else(|| crate::env_api_keys::get_env_api_key(&model.provider, None));

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    tokio::spawn(async move {
        let result = stream_pi_messages_inner(
            &model,
            &context,
            owned_options.as_ref(),
            api_key.as_deref(),
            &tx,
        )
        .await;
        if let Err(e) = result {
            let aborted = owned_options
                .as_ref()
                .and_then(|o| o.signal.as_ref())
                .map(|s| *s.borrow())
                .unwrap_or(false);
            let reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            let mut error_message = AssistantMessage {
                provider_thinking_level: None,
                content: vec![],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: reason.clone(),
                error_message: Some(e.to_string()),
                raw_stop_reason: None,
                end_turn: None,
                timestamp: chrono::Utc::now().timestamp_millis(),

                deferred: None,
            };
            // Match TS `createErrorEvent`: attach a structured diagnostic for
            // PiMessagesResponseError failures.
            if !aborted {
                let error: &(dyn std::error::Error + Send + Sync + 'static) = e.as_ref();
                if let Some(pme) = error.downcast_ref::<PiMessagesResponseError>() {
                    let diagnostic = create_assistant_message_diagnostic(
                        "pi_messages_response_failure",
                        Some(error),
                        Some(pme.diagnostic_details.clone()),
                    );
                    append_assistant_message_diagnostic(&mut error_message, diagnostic);
                }
            }
            let _ = tx.send(AssistantMessageEvent::Error {
                reason,
                error: error_message,
            });
        }
    });

    AssistantMessageEventStream::from_receiver(rx)
}

async fn stream_pi_messages_inner(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
    api_key: Option<&str>,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The pi-messages protocol requires an api key (match TS).
    let Some(api_key) = api_key.filter(|k| !k.is_empty()) else {
        return Err(format!("No API key provided for provider \"{}\"", model.provider).into());
    };
    let signal = options.and_then(|o| o.signal.clone());

    let mut url = format!("{}/messages", model.base_url.trim_end_matches('/'));
    if options.and_then(|o| o.debug).unwrap_or(false) {
        url.push_str("?debug=1");
    }
    // Normalize the shorthand `systemPrompt`/`tools` into a leading system
    // message and send only `{ messages }` (v0.87.1 `TranscriptContext`).
    let transcript_messages = crate::utils::transcript::normalize_context_typed(
        context.system_prompt.as_deref(),
        context.tools.as_deref(),
        &context.messages,
    );
    let payload = json!({
        "model": model.id,
        "context": { "messages": transcript_messages },
        "options": {
            "temperature": options.and_then(|o| o.temperature),
            "maxTokens": options.and_then(|o| o.max_tokens),
            "reasoning": options.and_then(|o| o.reasoning_effort.clone()),
            "cacheRetention": resolve_cache_retention(options),
            "sessionId": options.and_then(|o| o.session_id.clone()),
            "toolChoice": options.and_then(|o| o.tool_choice.clone()),
        },
    });
    // Allow extensions to modify the request payload (match TS `onPayload`).
    let payload = if let Some(on_payload) = options.and_then(|o| o.on_payload.as_ref()) {
        match on_payload(payload).await {
            Some(modified) => modified,
            None => return Err("Request cancelled by extension".into()),
        }
    } else {
        payload
    };

    // Check abort signal before sending.
    if let Some(ref rx) = signal {
        if *rx.borrow() {
            return Err("Request was aborted".into());
        }
    }

    let client = options
        .and_then(|o| o.http_client.clone())
        .map_or_else(reqwest::Client::new, |c| (*c).clone());
    let mut header_pairs: Vec<(String, String)> = vec![
        ("Authorization".to_string(), format!("Bearer {api_key}")),
        ("Accept".to_string(), "text/event-stream".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    if let Some(model_headers) = &model.headers {
        for (k, v) in model_headers {
            header_pairs.push((k.clone(), v.clone()));
        }
    }
    if let Some(headers) = options.and_then(|o| o.headers.clone()) {
        for (k, v) in headers {
            header_pairs.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&k));
            header_pairs.push((k, v));
        }
    }
    // Extension `before_provider_headers` hook (match TS `transformHeaders`).
    if let Some(on_headers) = options.and_then(|o| o.on_headers.as_ref()) {
        let map: std::collections::HashMap<String, String> = header_pairs.into_iter().collect();
        header_pairs = on_headers(map).await.into_iter().collect();
    }
    let mut request = client.post(&url).json(&payload);
    for (k, v) in &header_pairs {
        request = request.header(k, v);
    }
    let response = {
        use crate::utils::provider_retry::{
            retry_provider_request, ProviderHttpError, RetryProviderOptions,
        };
        let request = request.build()?;
        let request_ref = &request;
        let url_ref = &url;
        let model_ref = model;
        retry_provider_request(
            || {
                let client = client.clone();
                async move {
                    let req = request_ref.try_clone().ok_or_else(|| {
                        ProviderHttpError::new(None, "request body not cloneable")
                    })?;
                    let response = client.execute(req).await.map_err(|e| {
                        ProviderHttpError::new(e.status().map(|s| s.as_u16()), e.to_string())
                    })?;
                    let status = response.status();
                    let headers = response.headers().clone();
                    if !status.is_success() {
                        let body = response.text().await.unwrap_or_default();
                        let status_text = status.canonical_reason().unwrap_or("").to_string();
                        let pme = create_pi_messages_response_error(
                            model_ref,
                            url_ref,
                            status.as_u16(),
                            &status_text,
                            &body,
                        );
                        let mut err =
                            ProviderHttpError::new(Some(status.as_u16()), pme.to_string());
                        err.source = Some(Box::new(pme));
                        err.retry_after_ms = headers
                            .get("retry-after-ms")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.trim().parse::<f64>().ok());
                        err.retry_after = headers
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                        err.should_retry = headers
                            .get("x-should-retry")
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                        return Err(err);
                    }
                    Ok(response)
                }
            },
            RetryProviderOptions {
                max_retries: options.and_then(|o| o.max_retries),
                max_retry_delay_ms: options.and_then(|o| o.max_retry_delay_ms),
                signal: signal.clone(),
            },
        )
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
            if let Some(src) = e.source {
                src
            } else {
                e.message.into()
            }
        })?
    };
    // Notify extensions about the provider response (match TS `onResponse`).
    if let Some(on_provider_response) = options.and_then(|o| o.on_provider_response.as_ref()) {
        let status = response.status().as_u16();
        let resp_headers: std::collections::HashMap<String, String> = response
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        on_provider_response(status, resp_headers);
    }
    if response.content_length() == Some(0) {
        return Err(format!("{} response has no body", model.provider).into());
    }

    // Stream the SSE body incrementally (match TS `readPiMessagesEvents`).
    let mut converter = PiMessagesConverter::new(model);
    use futures::StreamExt;
    let bytes_stream = response.bytes_stream().map(|item| item.map(|b| b.to_vec()));
    let terminal = match read_pi_messages_events_stream(
        bytes_stream,
        tx,
        &mut converter,
        signal,
        crate::utils::idle::resolve_idle_timeout(options.and_then(|o| o.timeout_ms)),
    )
    .await
    {
        Ok(t) => t,
        // Abort: the Error(Aborted) event was already emitted inside the reader.
        Err(e) if e == "Request was aborted" => return Ok(()),
        // Idle timeout: the Error event was already emitted inside the reader.
        Err(e) if e.starts_with("Request timed out") => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if !terminal {
        return Err(format!("{} stream ended without a terminal event", model.provider).into());
    }

    Ok(())
}

/// Stream a completion from a pi-messages backend with simplified options.
#[must_use]
pub fn stream_simple_pi_messages(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    // Route through the shared helper (match TS `buildBaseOptions`) so
    // hooks, `http_client`, `sampling_params`, `tool_choice`, `service_tier`,
    // `reasoning_effort` and `thinking_budgets` are preserved.
    let full_opts =
        crate::providers::simple_options::build_base_options(model, context, options, None);
    stream_pi_messages(model, context, Some(&full_opts))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use serde_json::json;

    fn make_model() -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "radius-model".into(),
            name: "Radius Model".into(),
            api: "pi-messages".into(),
            provider: "radius".into(),
            base_url: "https://gateway.example".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".into()],
            cost: crate::types::ModelCost {
                input: 1.0,
                output: 2.0,
                cache_read: 0.1,
                cache_write: 0.2,
                tiers: vec![],
            },
            context_window: 128_000,
            max_tokens: 16_384,
            sampling_params: None,
            headers: None,
            compat: None,
        }
    }

    #[test]
    fn test_parse_pi_messages_event() {
        let raw = "data: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"Hello\"}\n";
        let event = parse_pi_messages_event(raw).unwrap();
        match event {
            PiMessagesEvent::TextDelta {
                content_index,
                delta,
            } => {
                assert_eq!(content_index, 0);
                assert_eq!(delta, "Hello");
            }
            _ => panic!("expected text_delta"),
        }
        assert!(parse_pi_messages_event("data: [DONE]").is_none());
        assert!(parse_pi_messages_event("").is_none());
    }

    #[test]
    fn test_read_pi_messages_events() {
        let body = b"data: {\"type\":\"start\"}\n\ndata: {\"type\":\"text_start\",\"contentIndex\":0}\n\ndata: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"Hi\"}\n\ndata: {\"type\":\"done\",\"reason\":\"stop\",\"usage\":{\"input\":1,\"output\":2,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":3,\"cost\":{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"total\":0}}}\n\n";
        let events = read_pi_messages_events(body);
        assert_eq!(events.len(), 4);
        assert!(matches!(events[3], PiMessagesEvent::Done { .. }));
    }

    #[test]
    fn test_converter_text_sequence() {
        let model = make_model();
        let mut converter = PiMessagesConverter::new(&model);
        let events = vec![
            PiMessagesEvent::Start,
            PiMessagesEvent::TextStart { content_index: 0 },
            PiMessagesEvent::TextDelta {
                content_index: 0,
                delta: "Hello".into(),
            },
            PiMessagesEvent::TextDelta {
                content_index: 0,
                delta: " world".into(),
            },
            PiMessagesEvent::TextEnd {
                content_index: 0,
                content: "Hello world".into(),
                content_signature: Some("sig-1".into()),
            },
            PiMessagesEvent::Done {
                reason: "stop".into(),
                usage: Usage::default(),
                response_id: Some("resp_1".into()),
                provider_thinking_level: None,
                rewrite: None,
            },
        ];
        let mut converted = Vec::new();
        for e in events {
            converted.push(converter.convert(e));
        }
        // Final Done carries the assembled message.
        match converted.last().unwrap() {
            AssistantMessageEvent::Done { message, .. } => {
                assert_eq!(message.content.len(), 1);
                match &message.content[0] {
                    ContentBlock::Text {
                        text,
                        text_signature,
                        ..
                    } => {
                        assert_eq!(text, "Hello world");
                        assert_eq!(text_signature.as_deref(), Some("sig-1"));
                    }
                    _ => panic!("expected text block"),
                }
                assert_eq!(message.stop_reason, StopReason::Stop);
                assert_eq!(message.response_id.as_deref(), Some("resp_1"));
            }
            _ => panic!("expected done"),
        }
    }

    #[test]
    fn test_converter_toolcall_sequence() {
        let model = make_model();
        let mut converter = PiMessagesConverter::new(&model);
        let events = vec![
            PiMessagesEvent::ToolcallStart {
                content_index: 0,
                id: "call_1".into(),
                tool_name: "get_weather".into(),
            },
            PiMessagesEvent::ToolcallDelta {
                content_index: 0,
                delta: "{\"city\":".into(),
            },
            PiMessagesEvent::ToolcallDelta {
                content_index: 0,
                delta: "\"NYC\"}".into(),
            },
            PiMessagesEvent::ToolcallEnd {
                content_index: 0,
                tool_call: ToolCall {
                    type_field: "toolCall".into(),
                    id: "call_1".into(),
                    name: "get_weather".into(),
                    arguments: json!({"city": "NYC"}),
                    thought_signature: None,
                    namespace: None,
                },
            },
            PiMessagesEvent::Done {
                reason: "toolUse".into(),
                usage: Usage::default(),
                response_id: None,
                provider_thinking_level: None,
                rewrite: None,
            },
        ];
        let mut converted = Vec::new();
        for e in events {
            converted.push(converter.convert(e));
        }
        // toolcall_delta parses the accumulated JSON incrementally.
        match &converted[2] {
            AssistantMessageEvent::ToolCallDelta { partial, .. } => match &partial.content[0] {
                ContentBlock::ToolCall { arguments, .. } => {
                    assert_eq!(arguments, &json!({"city": "NYC"}));
                }
                _ => panic!("expected tool call block"),
            },
            _ => panic!("expected toolcall_delta"),
        }
        match converted.last().unwrap() {
            AssistantMessageEvent::Done { message, .. } => {
                assert_eq!(message.stop_reason, StopReason::ToolUse);
                match &message.content[0] {
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } => {
                        assert_eq!(id, "call_1");
                        assert_eq!(name, "get_weather");
                        assert_eq!(arguments, &json!({"city": "NYC"}));
                    }
                    _ => panic!("expected tool call block"),
                }
            }
            _ => panic!("expected done"),
        }
    }

    #[test]
    fn test_converter_toolcall_end_with_out_of_range_index_does_not_panic() {
        // A malformed stream can send toolcall_end without a matching
        // toolcall_start. TS throws a catchable TypeError; Rust must not
        // panic, and the slot helper extends the content vector instead.
        let model = make_model();
        let mut converter = PiMessagesConverter::new(&model);
        let event = PiMessagesEvent::ToolcallEnd {
            content_index: 5,
            tool_call: ToolCall {
                type_field: "toolCall".into(),
                id: "call_5".into(),
                name: "get_weather".into(),
                arguments: json!({"city": "NYC"}),
                thought_signature: None,
                namespace: None,
            },
        };
        let converted = converter.convert(event);
        assert!(matches!(
            converted,
            AssistantMessageEvent::ToolCallEnd {
                content_index: 5,
                ..
            }
        ));
        assert_eq!(converter.partial.content.len(), 6);
        assert!(matches!(
            &converter.partial.content[5],
            ContentBlock::ToolCall { id, .. } if id == "call_5"
        ));
    }

    #[test]
    fn test_converter_done_carries_provider_thinking_level() {
        let model = make_model();
        let mut converter = PiMessagesConverter::new(&model);
        let converted = converter.convert(PiMessagesEvent::Done {
            reason: "stop".into(),
            usage: Usage::default(),
            response_id: None,
            provider_thinking_level: Some("high".into()),
            rewrite: None,
        });
        match converted {
            AssistantMessageEvent::Done { message, .. } => {
                assert_eq!(message.provider_thinking_level.as_deref(), Some("high"));
            }
            _ => panic!("expected done"),
        }
    }

    #[test]
    fn test_converter_error_and_rewrite_diagnostic() {
        let model = make_model();
        let mut converter = PiMessagesConverter::new(&model);
        let rewrite = PiMessagesRewriteImpact {
            policy_id: "policy-1".into(),
            policy_version: 3,
            changed: true,
            token_count_change: -12,
            message_count_change: -1,
            system_prompt_changed: true,
        };
        let event = PiMessagesEvent::Error {
            reason: "error".into(),
            usage: Usage::default(),
            error_message: Some("upstream failed".into()),
            response_id: Some("resp_2".into()),
            provider_thinking_level: None,
            rewrite: Some(rewrite),
        };
        match converter.convert(event) {
            AssistantMessageEvent::Error { reason, error } => {
                assert_eq!(reason, StopReason::Error);
                assert_eq!(error.error_message.as_deref(), Some("upstream failed"));
                assert_eq!(error.response_id.as_deref(), Some("resp_2"));
                let diags = error.diagnostics.unwrap();
                // Structured diagnostic shape (match TS).
                assert_eq!(diags[0].type_field, "pi_messages_rewrite");
                let details = diags[0].details.as_ref().unwrap();
                assert_eq!(details["policyId"], "policy-1");
            }
            _ => panic!("expected error"),
        }
    }

    #[test]
    fn test_error_body_parsing() {
        let body = r#"{"error":{"message":"bad request","code":"E123"}}"#;
        let error_body = parse_pi_messages_error_body(body).unwrap();
        let message =
            format_pi_messages_response_error(400, "Bad Request", body, Some(&error_body));
        assert!(message.contains("bad request"));
        assert!(message.contains("E123"));
        // Non-object error field is not parsed.
        assert!(parse_pi_messages_error_body(r#"{"error":"boom"}"#).is_none());
    }

    #[test]
    fn test_create_response_error_diagnostic_details() {
        let model = make_model();
        let err = create_pi_messages_response_error(
            &model,
            "https://gateway.example/messages",
            502,
            "Bad Gateway",
            r#"{"error":{"message":"upstream failed","code":"E_UPSTREAM"}}"#,
        );
        assert_eq!(
            err.to_string(),
            "502 Bad Gateway: upstream failed (E_UPSTREAM)"
        );
        assert_eq!(err.code.as_deref(), Some("E_UPSTREAM"));
        let details = &err.diagnostic_details;
        assert_eq!(details["version"], 1);
        assert_eq!(details["provider"], "radius");
        assert_eq!(details["model"], "radius-model");
        assert_eq!(details["status"], 502);
        assert!(details.contains_key("error"));
        assert!(!details.contains_key("body"));
        // Non-JSON bodies attach the truncated body instead.
        let err =
            create_pi_messages_response_error(&model, "u", 500, "Internal Server Error", "oops");
        assert!(err.diagnostic_details.contains_key("body"));
        assert!(!err.diagnostic_details.contains_key("error"));
    }

    #[test]
    fn test_truncate_diagnostic_string_is_utf16_safe() {
        assert_eq!(truncate_diagnostic_string("你好"), "你好");

        // 5000 emoji == 10000 UTF-16 units. The old byte slice would panic
        // because byte 8192 falls inside an emoji; the safe cut keeps 4096
        // emoji (8192 units) and never splits a surrogate pair.
        let long = "😀".repeat(5000);
        assert_eq!(
            truncate_diagnostic_string(&long),
            format!("{}…", "😀".repeat(4096))
        );

        // CJK characters are one UTF-16 unit each, so exactly 8192 are kept.
        let cjk = "你".repeat(9000);
        assert_eq!(
            truncate_diagnostic_string(&cjk),
            format!("{}…", "你".repeat(8192))
        );
    }

    #[tokio::test]
    async fn test_stream_pi_messages_end_to_end() {
        // Mock pi-messages backend: serves an SSE event stream for POST /messages.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
                let body = concat!(
                    "data: {\"type\":\"start\"}\n\n",
                    "data: {\"type\":\"text_start\",\"contentIndex\":0}\n\n",
                    "data: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"Hello\"}\n\n",
                    "data: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\" world\"}\n\n",
                    "data: {\"type\":\"done\",\"reason\":\"stop\",\"usage\":{\"input\":1,\"output\":2,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":3,\"cost\":{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"total\":0}}}\n\n",
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
            }
        });

        let mut model = make_model();
        model.base_url = format!("http://{addr}");
        let context = Context {
            system_prompt: Some("You are helpful".into()),
            messages: vec![],
            tools: None,
        };
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            debug: Some(true),
            ..Default::default()
        };
        let mut stream = stream_pi_messages(&model, &context, Some(&opts));

        use futures::StreamExt;
        let mut kinds = Vec::new();
        let mut final_message: Option<AssistantMessage> = None;
        while let Some(ev) = stream.next().await {
            match ev {
                AssistantMessageEvent::Start { .. } => kinds.push("start"),
                AssistantMessageEvent::TextStart { .. } => kinds.push("text_start"),
                AssistantMessageEvent::TextDelta { .. } => kinds.push("text_delta"),
                AssistantMessageEvent::Done { message, .. } => {
                    kinds.push("done");
                    final_message = Some(message);
                }
                AssistantMessageEvent::Error { error, .. } => {
                    kinds.push("error");
                    eprintln!("unexpected error: {:?}", error.error_message);
                }
                _ => kinds.push("other"),
            }
        }
        assert_eq!(
            kinds,
            vec!["start", "text_start", "text_delta", "text_delta", "done"]
        );
        let message = final_message.expect("terminal done event");
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert_eq!(message.content.len(), 1);
        match &message.content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "Hello world"),
            _ => panic!("expected text block"),
        }
        assert_eq!(message.usage.total_tokens, 3);
    }

    #[tokio::test]
    async fn test_stream_pi_messages_http_error_with_diagnostic() {
        // Mock backend returning a structured error body; the error event must
        // carry a `pi_messages_response_failure` diagnostic.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
                let body = r#"{"error":{"message":"upstream failed","code":"E_UPSTREAM"}}"#;
                let resp = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
            }
        });

        let mut model = make_model();
        model.base_url = format!("http://{addr}");
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            ..Default::default()
        };
        let mut stream = stream_pi_messages(&model, &context, Some(&opts));

        use futures::StreamExt;
        let mut error_event: Option<AssistantMessage> = None;
        while let Some(ev) = stream.next().await {
            if let AssistantMessageEvent::Error { error, .. } = ev {
                error_event = Some(error);
            }
        }
        let error = error_event.expect("error event");
        let msg = error.error_message.as_deref().expect("error message");
        assert!(msg.contains("upstream failed"), "got: {msg}");
        assert!(msg.contains("E_UPSTREAM"), "got: {msg}");
        // Structured diagnostic attached (match TS createErrorEvent).
        let diags = error.diagnostics.as_ref().expect("diagnostics");
        assert_eq!(diags[0].type_field, "pi_messages_response_failure");
        let details = diags[0].details.as_ref().unwrap();
        assert_eq!(details["status"], 502);
        assert_eq!(details["error"]["code"], "E_UPSTREAM");
        let error_info = diags[0].error.as_ref().unwrap();
        assert!(error_info.message.contains("upstream failed"));
    }
}

#[cfg(test)]
mod abort_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use futures::StreamExt;

    fn abort_test_model(addr: &str) -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "pi-test".to_string(),
            name: "Pi Test".to_string(),
            api: "pi-messages".to_string(),
            provider: "pi-messages".to_string(),
            base_url: format!("http://{addr}"),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            cost: crate::types::ModelCost::default(),
            context_window: 128_000,
            max_tokens: 4096,
            sampling_params: None,
            headers: None,
            compat: None,
        }
    }

    /// Aborting mid-stream must interrupt the idle SSE read immediately and
    /// mark the message `StopReason::Aborted` (matching TS active abort).
    #[tokio::test]
    async fn abort_interrupts_idle_sse_stream_and_marks_aborted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            // One text delta, then hold the connection open (idle stream).
            let body = concat!(
                "data: {\"type\":\"start\"}\n\n",
                "data: {\"type\":\"text_start\",\"contentIndex\":0}\n\n",
                "data: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"Hello\"}\n\n",
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{}",
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let model = abort_test_model(&addr.to_string());
        let context = Context {
            system_prompt: Some("You are helpful".into()),
            messages: vec![],
            tools: None,
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            signal: Some(rx),
            ..Default::default()
        };
        let mut stream = stream_pi_messages(&model, &context, Some(&opts));

        let mut saw_delta = false;
        for _ in 0..100 {
            match tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await {
                Ok(Some(AssistantMessageEvent::TextDelta { .. })) => {
                    saw_delta = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("stream ended before abort"),
                Err(_) => {}
            }
        }
        assert!(saw_delta, "must receive the text delta first");

        tx.send(true).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .unwrap_or_else(|_| panic!("abort must interrupt the idle stream within 5s"))
            .unwrap_or_else(|| panic!("stream must yield an event after abort"));
        match result {
            AssistantMessageEvent::Error { reason, error } => {
                assert_eq!(reason, StopReason::Aborted);
                assert_eq!(error.stop_reason, StopReason::Aborted);
                assert_eq!(error.error_message.as_deref(), Some("Request was aborted"));
            }
            other => panic!("expected Error(Aborted), got {other:?}"),
        }
    }

    /// A signal that is already aborted before the request is sent must still
    /// surface as `StopReason::Aborted`.
    #[tokio::test]
    async fn pre_aborted_signal_marks_error_as_aborted() {
        let model = abort_test_model("127.0.0.1:1");
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        let (_tx, rx) = tokio::sync::watch::channel(true);
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            signal: Some(rx),
            ..Default::default()
        };
        let mut stream = stream_pi_messages(&model, &context, Some(&opts));
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .unwrap_or_else(|_| panic!("pre-aborted stream must finish promptly"))
            .unwrap_or_else(|| panic!("stream must yield the terminal error event"));
        match event {
            AssistantMessageEvent::Error { reason, error } => {
                assert_eq!(reason, StopReason::Aborted);
                assert_eq!(error.stop_reason, StopReason::Aborted);
                assert_eq!(error.error_message.as_deref(), Some("Request was aborted"));
            }
            other => panic!("expected Error(Aborted), got {other:?}"),
        }
        assert!(stream.next().await.is_none());
    }
}
