//! `OpenAI` Responses API provider.
//!
//! Thin wrapper around the `OpenAI` Responses API (`/v1/responses`) using
//! reqwest for HTTP and SSE streaming. Converts between pi-ai types and the
//! Responses API wire format.
//!
//! Ported from `packages/ai/src/api/openai-responses.ts` +
//! `packages/ai/src/api/openai-responses-shared.ts`.

use std::collections::HashMap;

use reqwest::Client as HttpClient;
use serde_json::{json, Value};

use crate::types::{
    AssistantMessage, AssistantMessageEvent, CacheRetention, ContentBlock, Context, Message, Model,
    OpenAIResponsesCompat, SessionAffinityFormat, SimpleStreamOptions, StopReason, StreamOptions,
    Tool, Usage,
};
use crate::utils::event_stream::AssistantMessageEventStream;
use crate::utils::json_parse::parse_streaming_json;

/// OpenAI Responses rejects `max_output_tokens` below 16:
/// https://github.com/earendil-works/pi/issues/6265
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u64 = 16;
const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

/// Providers whose tool call ids carry the `callId|itemId` form.
const OPENAI_TOOL_CALL_PROVIDERS: &[&str] = &["openai", "openai-codex", "opencode"];

// ============================================================================
// Compat resolution (match TS `getCompat` / `detectSessionAffinityFormat`)
// ============================================================================

fn detect_session_affinity_format(model: &Model) -> SessionAffinityFormat {
    if model.provider == "openrouter" || model.base_url.contains("openrouter.ai") {
        SessionAffinityFormat::Openrouter
    } else {
        SessionAffinityFormat::Openai
    }
}

fn get_compat(model: &Model) -> OpenAIResponsesCompat {
    match &model.compat {
        Some(crate::types::ModelCompat::OpenAIResponses(compat)) => compat.clone(),
        _ => OpenAIResponsesCompat {
            supports_developer_role: None,
            session_affinity_format: None,
            supports_long_cache_retention: None,
            supports_strict_mode: None,
            supports_openai_grammar_tools: None,
            supports_tool_search: None,
            supports_additional_tools: None,
            supports_explicit_prompt_cache_mode: None,
            supports_max_output_tokens: None,
            supports_mid_convo_system_messages: None,
            supports_mid_convo_tool_additions: None,
        },
    }
}

fn compat_supports_developer_role(compat: &OpenAIResponsesCompat) -> bool {
    compat.supports_developer_role.unwrap_or(true)
}

fn compat_session_affinity_format(
    model: &Model,
    compat: &OpenAIResponsesCompat,
) -> SessionAffinityFormat {
    compat
        .session_affinity_format
        .clone()
        .unwrap_or_else(|| detect_session_affinity_format(model))
}

fn compat_supports_long_cache_retention(compat: &OpenAIResponsesCompat) -> bool {
    compat.supports_long_cache_retention.unwrap_or(true)
}

fn compat_supports_strict_mode(compat: &OpenAIResponsesCompat) -> bool {
    compat.supports_strict_mode.unwrap_or(false)
}

// ============================================================================
// Service tier pricing (match TS `getServiceTierCostMultiplier` / `applyServiceTierPricing`)
// ============================================================================

fn get_service_tier_cost_multiplier(model_id: &str, service_tier: Option<&str>) -> f64 {
    match service_tier {
        Some("flex") => 0.5,
        Some("priority") => {
            if model_id == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    }
}

fn apply_service_tier_pricing(usage: &mut Usage, model_id: &str, service_tier: Option<&str>) {
    let multiplier = get_service_tier_cost_multiplier(model_id, service_tier);
    if multiplier == 1.0 {
        return;
    }
    usage.cost.input *= multiplier;
    usage.cost.output *= multiplier;
    usage.cost.cache_read *= multiplier;
    usage.cost.cache_write *= multiplier;
    usage.cost.total =
        usage.cost.input + usage.cost.output + usage.cost.cache_read + usage.cost.cache_write;
}

// ============================================================================
// Provider retry (match TS `retryProviderRequest` / `isRetryableProviderError`)// ============================================================================
// GitHub Copilot dynamic headers (match TS `buildCopilotDynamicHeaders`)
// ============================================================================

fn infer_copilot_initiator(messages: &[Message]) -> &'static str {
    match messages.last() {
        Some(Message::User { .. }) => "user",
        _ => "agent",
    }
}

fn has_copilot_vision_input(messages: &[Message]) -> bool {
    messages.iter().any(|msg| match msg {
        Message::User { content, .. } | Message::ToolResult { content, .. } => content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image { .. })),
        _ => false,
    })
}

fn build_copilot_dynamic_headers(messages: &[Message]) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            "X-Initiator".to_string(),
            infer_copilot_initiator(messages).to_string(),
        ),
        (
            "Openai-Intent".to_string(),
            "conversation-edits".to_string(),
        ),
    ];
    if has_copilot_vision_input(messages) {
        headers.push(("Copilot-Vision-Request".to_string(), "true".to_string()));
    }
    headers
}

// ============================================================================
// Hash helpers (match TS `shortHash` exactly for deterministic ids)
// ============================================================================

fn to_base36(mut n: u32) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut s = Vec::new();
    while n > 0 {
        s.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

/// Fast deterministic hash to shorten long strings (matches TS `shortHash`).
pub(super) fn short_hash(s: &str) -> String {
    let mut h1: u32 = 0xdeadbeef;
    let mut h2: u32 = 0x41c6ce57;
    for ch in s.chars() {
        let c = ch as u32;
        h1 = (h1 ^ c).wrapping_mul(2654435761);
        h2 = (h2 ^ c).wrapping_mul(1597334677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    format!("{}{}", to_base36(h2), to_base36(h1))
}

// ============================================================================
// Tool call id normalization (match TS `normalizeIdPart` / `normalizeToolCallId`)
// ============================================================================

fn normalize_id_part(part: &str) -> String {
    let sanitized: String = part
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let truncated: String = if sanitized.len() > 64 {
        sanitized.chars().take(64).collect()
    } else {
        sanitized
    };
    truncated.trim_end_matches('_').to_string()
}

fn build_foreign_responses_item_id(item_id: &str) -> String {
    let normalized = format!("fc_{}", short_hash(item_id));
    if normalized.len() > 64 {
        normalized.chars().take(64).collect()
    } else {
        normalized
    }
}

fn normalize_tool_call_id(
    id: &str,
    model: &Model,
    source_provider: &str,
    source_api: &str,
) -> String {
    if !OPENAI_TOOL_CALL_PROVIDERS.contains(&model.provider.as_str()) {
        return normalize_id_part(id);
    }
    if !id.contains('|') {
        return normalize_id_part(id);
    }
    let (call_id, item_id) = id.split_once('|').unwrap_or((id, ""));
    let normalized_call_id = normalize_id_part(call_id);
    let is_foreign = source_provider != model.provider || source_api != model.api;
    let mut normalized_item_id = if is_foreign {
        build_foreign_responses_item_id(item_id)
    } else {
        normalize_id_part(item_id)
    };
    if !normalized_item_id.starts_with("fc_") {
        normalized_item_id = normalize_id_part(&format!("fc_{normalized_item_id}"));
    }
    format!("{normalized_call_id}|{normalized_item_id}")
}

// ============================================================================
// Text signature helpers (match TS `encodeTextSignatureV1` / `parseTextSignature`)
// ============================================================================

fn encode_text_signature_v1(id: &str, phase: Option<&str>) -> String {
    match phase {
        Some(p) => json!({ "v": 1, "id": id, "phase": p }).to_string(),
        None => json!({ "v": 1, "id": id }).to_string(),
    }
}

fn parse_text_signature(signature: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(sig) = signature else {
        return (None, None);
    };
    if sig.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(sig) {
            if parsed.get("v").and_then(Value::as_u64) == Some(1)
                && parsed.get("id").and_then(Value::as_str).is_some()
            {
                let id = parsed["id"].as_str().unwrap_or_default().to_string();
                let phase = parsed
                    .get("phase")
                    .and_then(Value::as_str)
                    .map(String::from);
                return (Some(id), phase);
            }
        }
    }
    (Some(sig.to_string()), None)
}

// ============================================================================
// Tool result output conversion
// ============================================================================

fn convert_tool_result_output(model: &Model, content: &[ContentBlock]) -> Value {
    let text_result: String = content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let images: Vec<&ContentBlock> = content
        .iter()
        .filter(|b| matches!(b, ContentBlock::Image { .. }))
        .collect();
    let has_text = !text_result.is_empty();

    if images.is_empty() || !model.input.iter().any(|i| i == "image") {
        let text = if has_text {
            text_result
        } else if !images.is_empty() {
            "(see attached image)".to_string()
        } else {
            "(no tool output)".to_string()
        };
        return Value::String(text);
    }

    let mut output: Vec<Value> = Vec::new();
    if has_text {
        output.push(json!({ "type": "input_text", "text": text_result }));
    }
    for image in images {
        if let ContentBlock::Image { data, mime_type } = image {
            output.push(json!({
                "type": "input_image",
                "detail": "auto",
                "image_url": format!("data:{mime_type};base64,{data}"),
            }));
        }
    }
    Value::Array(output)
}

// ============================================================================
// Message conversion (pi-ai → Responses API input items)
// ============================================================================

fn assistant_text_message(
    text: &str,
    text_signature: Option<&str>,
    text_block_index: &mut usize,
    msg_index: usize,
) -> Value {
    let (parsed_id, phase) = parse_text_signature(text_signature);
    let fallback_id = if *text_block_index == 0 {
        format!("msg_pi_{msg_index}")
    } else {
        format!("msg_pi_{msg_index}_{text_block_index}")
    };
    *text_block_index += 1;
    let msg_id = match parsed_id {
        Some(id) if id.len() > 64 => format!("msg_{}", short_hash(&id)),
        Some(id) => id,
        None => fallback_id,
    };
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("message"));
    obj.insert("role".into(), json!("assistant"));
    obj.insert(
        "content".into(),
        json!([{ "type": "output_text", "text": text, "annotations": [] }]),
    );
    obj.insert("status".into(), json!("completed"));
    obj.insert("id".into(), json!(msg_id));
    if let Some(p) = phase {
        obj.insert("phase".into(), json!(p));
    }
    Value::Object(obj)
}

/// Convert pi-ai messages to Responses API `input` items.
#[cfg(test)]
fn convert_responses_messages(
    model: &Model,
    context: &Context,
    anchors_additions: bool,
    compat: &OpenAIResponsesCompat,
) -> Result<Vec<Value>, String> {
    convert_responses_messages_inner(model, context, anchors_additions, compat, false)
}

fn convert_responses_messages_inner(
    model: &Model,
    context: &Context,
    anchors_additions: bool,
    compat: &OpenAIResponsesCompat,
    native_system_messages: bool,
) -> Result<Vec<Value>, String> {
    let mut messages: Vec<Value> = Vec::new();
    let instruction_role = if model.reasoning && compat_supports_developer_role(compat) {
        "developer"
    } else {
        "system"
    };

    // Deferred-tool loading mode (TS `deferredToolsMode`): message-anchored
    // `additional_tools` preferred when supported, else client-executed tool
    // search, else no deferred loading at all.
    let deferred_tools_mode = if compat.supports_additional_tools.unwrap_or(false) {
        Some("additional-tools")
    } else if compat.supports_tool_search.unwrap_or(false) {
        Some("tool-search")
    } else {
        None
    };
    // Loaded tool names, deduplicated across the whole message list (TS
    // `loadedToolNames` at `convertResponsesMessages` scope).

    // Map of grammar-constrained tool name -> input property.
    let supports_openai_grammar_tools = compat.supports_openai_grammar_tools.unwrap_or(false);
    let grammar_tool_input_properties =
        grammar_tool_input_properties(context, supports_openai_grammar_tools);

    if !native_system_messages {
        if let Some(sp) = &context.system_prompt {
            messages.push(json!({ "role": instruction_role, "content": sp }));
        }
    }

    let mut msg_index = 0usize;

    // 注意：tool call id 归一化与图片降级由调用方先执行
    // `transform_messages`（对齐 TS transformMessages），这里不再重复。
    for msg in &context.messages {
        match msg {
            Message::User { content, .. } => {
                let mut items: Vec<Value> = Vec::new();
                for b in content {
                    match b {
                        ContentBlock::Text { text, .. } => {
                            items.push(json!({ "type": "input_text", "text": text }));
                        }
                        ContentBlock::Image { data, mime_type } => {
                            items.push(json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{mime_type};base64,{data}"),
                            }));
                        }
                        _ => {}
                    }
                }
                if items.is_empty() {
                    continue;
                }
                messages.push(json!({ "role": "user", "content": items }));
            }
            Message::Assistant {
                content,
                api,
                provider,
                model: msg_model,
                ..
            } => {
                let is_same_provider_and_api = provider == &model.provider && api == &model.api;
                let is_same_model = is_same_provider_and_api && msg_model == &model.id;
                // TS `isDifferentModel`: same provider + api but a different
                // model. Cross-provider messages are NOT "different model".
                let is_different_model = is_same_provider_and_api && msg_model != &model.id;
                let mut output: Vec<Value> = Vec::new();
                let mut text_block_index = 0usize;

                for b in content {
                    match b {
                        ContentBlock::Thinking {
                            thinking,
                            thinking_signature,
                            redacted,
                        } => {
                            // transformMessages thinking handling: redacted only for the
                            // same model; same model + signature → replay the reasoning
                            // item; empty → drop; different model → plain text.
                            if redacted.unwrap_or(false) {
                                if is_same_model {
                                    if let Some(sig) = thinking_signature {
                                        if let Ok(v) = serde_json::from_str::<Value>(sig) {
                                            output.push(v);
                                        }
                                    }
                                }
                            } else if is_same_model && thinking_signature.is_some() {
                                if let Some(sig) = thinking_signature {
                                    if let Ok(v) = serde_json::from_str::<Value>(sig) {
                                        output.push(v);
                                    }
                                }
                            } else if !thinking.trim().is_empty() && !is_same_model {
                                output.push(assistant_text_message(
                                    thinking,
                                    None,
                                    &mut text_block_index,
                                    msg_index,
                                ));
                            }
                        }
                        ContentBlock::Text {
                            text,
                            text_signature,
                            ..
                        } => {
                            output.push(assistant_text_message(
                                text,
                                text_signature.as_deref(),
                                &mut text_block_index,
                                msg_index,
                            ));
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            namespace,
                            ..
                        } => {
                            // transform_messages 已对跨模型消息归一化 id。
                            let used_id = id.clone();
                            let (call_id, item_id_raw) =
                                used_id.split_once('|').unwrap_or((&used_id, ""));
                            let mut item_id: Option<String> = Some(item_id_raw.to_string());
                            let custom_input_property = grammar_tool_input_properties.get(name);
                            // TS: a tool-call namespace only replays on the
                            // same model. The deferred-tool exception went away
                            // with the request-level split (#9548).
                            let can_replay_namespace = is_same_model;
                            // Drop non-fc_* ids and foreign fc_* ids (unless the
                            // tool is grammar-constrained, which keeps its id).
                            // Match TS: drop iff `(isDifferentModel && fc_)` OR
                            // `(!grammar && !fc_)`.
                            if (is_different_model && item_id_raw.starts_with("fc_"))
                                || (custom_input_property.is_none()
                                    && !item_id_raw.starts_with("fc_"))
                            {
                                item_id = None;
                            }
                            if let Some(property) = custom_input_property {
                                let input = get_grammar_tool_input(name, arguments, property)?;
                                let mut obj = serde_json::Map::new();
                                obj.insert("type".into(), json!("custom_tool_call"));
                                obj.insert("call_id".into(), json!(call_id));
                                obj.insert("name".into(), json!(name));
                                obj.insert("input".into(), json!(input));
                                if let Some(iid) = item_id {
                                    obj.insert("id".into(), json!(iid));
                                }
                                // TS 0.84.2 (#7709): replay the namespace for
                                // dynamically loaded / namespaced tools.
                                if can_replay_namespace {
                                    if let Some(ns) = namespace {
                                        obj.insert("namespace".into(), json!(ns));
                                    }
                                }
                                output.push(Value::Object(obj));
                            } else {
                                let mut obj = serde_json::Map::new();
                                obj.insert("type".into(), json!("function_call"));
                                obj.insert("call_id".into(), json!(call_id));
                                obj.insert("name".into(), json!(name));
                                obj.insert(
                                    "arguments".into(),
                                    json!(serde_json::to_string(arguments).unwrap_or_default()),
                                );
                                if let Some(iid) = item_id {
                                    obj.insert("id".into(), json!(iid));
                                }
                                if can_replay_namespace {
                                    if let Some(ns) = namespace {
                                        obj.insert("namespace".into(), json!(ns));
                                    }
                                }
                                output.push(Value::Object(obj));
                            }
                        }
                        _ => {}
                    }
                }
                if !output.is_empty() {
                    messages.extend(output);
                }
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } => {
                // transform_messages 已归一化 toolResult 的 toolCallId。
                let used_id = tool_call_id.clone();
                let call_id = used_id.split('|').next().unwrap_or(&used_id).to_string();
                let output = convert_tool_result_output(model, content);
                if grammar_tool_input_properties.contains_key(tool_name) {
                    messages.push(json!({
                        "type": "custom_tool_call_output",
                        "call_id": call_id,
                        "output": output,
                    }));
                } else {
                    messages.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output,
                    }));
                }
            }
            // Later system messages only reach this point on models that accept
            // them natively; otherwise the transcript is collapsed first.
            // The leading system message carries the prompt; later ones render
            // as in-place updates (TS `convertResponsesMessages`).
            Message::System { tools_added, .. } => {
                if native_system_messages {
                    let text = if msg_index == 0 {
                        crate::utils::transcript::typed_system_message_text(msg)
                    } else {
                        crate::utils::transcript::typed_render_system_message_update(msg)
                    };
                    if !text.is_empty() {
                        messages.push(json!({ "role": instruction_role, "content": text }));
                    }
                }

                // Tool changes are anchored on the system message that declared
                // them, and only when additions may anchor the request list
                // (TS `appendSystemToolAdditions`). The request-level deferred
                // split was removed with #9548.
                let additions: Vec<Tool> = if anchors_additions {
                    tools_added.clone().unwrap_or_default()
                } else {
                    Vec::new()
                };
                if additions.is_empty() {
                    continue;
                }
                if deferred_tools_mode == Some("additional-tools") {
                    messages.push(json!({
                        "type": "additional_tools",
                        "role": "developer",
                        "tools": convert_responses_tools(
                            &additions,
                            compat_supports_strict_mode(compat),
                            supports_openai_grammar_tools,
                            false,
                        )
                        .unwrap_or_default(),
                    }));
                } else if deferred_tools_mode == Some("tool-search") {
                    let names: Vec<String> = additions.iter().map(|t| t.name.clone()).collect();
                    let search_call_id = format!(
                        "pi_tool_load_{}",
                        short_hash(&format!("{msg_index}:{}", names.join(",")))
                    );
                    messages.push(json!({
                        "type": "tool_search_call",
                        "call_id": search_call_id,
                        "execution": "client",
                        "status": "completed",
                        "arguments": { "query": names.join(" "), "limit": names.len() },
                    }));
                    messages.push(json!({
                        "type": "tool_search_output",
                        "call_id": search_call_id,
                        "execution": "client",
                        "status": "completed",
                        "tools": convert_responses_tools(
                            &additions,
                            compat_supports_strict_mode(compat),
                            supports_openai_grammar_tools,
                            true,
                        )
                        .unwrap_or_default(),
                    }));
                }
            }
        }
        msg_index += 1;
    }

    Ok(messages)
}

// ============================================================================
// Tool conversion
// ============================================================================

// ============================================================================
// Constrained sampling (match TS `constrained-sampling.ts`)
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) struct GrammarConstrainedSampling {
    pub(crate) format: &'static str,
    pub(crate) definition: String,
    pub(crate) input_property: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct GrammarToolInputJsonBuffer {
    input: String,
    started: bool,
    closed: bool,
}

pub(crate) fn get_grammar_tool_input(
    tool_name: &str,
    arguments: &serde_json::Value,
    input_property: &str,
) -> Result<String, String> {
    match arguments.get(input_property).and_then(Value::as_str) {
        Some(s) => Ok(s.to_string()),
        None => Err(format!(
            "Grammar tool call \"{tool_name}\" requires argument \"{input_property}\" to be a string."
        )),
    }
}

fn append_grammar_tool_input_json_delta(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
    next_input: &str,
    close: bool,
) -> Result<Option<String>, String> {
    if buffer.closed {
        if close && next_input == buffer.input {
            return Ok(None);
        }
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed after it was closed"
        ));
    }
    if !next_input.starts_with(&buffer.input) {
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed non-monotonically"
        ));
    }

    let input_delta = &next_input[buffer.input.len()..];
    if !close && input_delta.is_empty() {
        return Ok(None);
    }

    let mut delta = String::new();
    if !buffer.started {
        delta.push('{');
        delta.push_str(&format!("\"{input_property}\":\""));
        buffer.started = true;
    }
    // JSON-escape the delta without surrounding quotes (TS uses JSON.stringify(...).slice(1,-1))
    let escaped = serde_json::to_string(input_delta).unwrap_or_default();
    delta.push_str(&escaped[1..escaped.len().saturating_sub(1)]);
    buffer.input = next_input.to_string();

    if close {
        delta.push_str("\"}");
        buffer.closed = true;
    }
    Ok(Some(delta))
}

fn infer_grammar_input_property(tool: &Tool) -> Result<String, String> {
    let schema = &tool.parameters;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("grammar constrained sampling requires an object parameter schema".into());
    }
    let required = schema.get("required").and_then(Value::as_array);
    let Some(required) = required else {
        return Err(
            "grammar constrained sampling requires exactly one required string property".into(),
        );
    };
    if required.len() != 1 {
        return Err(
            "grammar constrained sampling requires exactly one required string property".into(),
        );
    }
    let Some(input_property) = required[0].as_str() else {
        return Err(
            "grammar constrained sampling requires exactly one required string property".into(),
        );
    };
    let props = schema.get("properties").and_then(Value::as_object);
    let Some(prop) = props.and_then(|p| p.get(input_property)) else {
        return Err(format!(
            "grammar constrained sampling requires a properties entry for {input_property}"
        ));
    };
    if prop.get("type").and_then(Value::as_str) != Some("string") {
        return Err(format!(
            "grammar constrained sampling property {input_property} must have type string"
        ));
    }
    Ok(input_property.to_string())
}

pub(crate) fn resolve_json_schema_strict_sampling(
    tool: &Tool,
    supports_strict_mode: bool,
) -> Result<Option<bool>, String> {
    let Some(config) = &tool.constrained_sampling else {
        return Ok(None);
    };
    let crate::types::ConstrainedSamplingConfig::JsonSchema { strict } = config else {
        return Ok(None);
    };
    if supports_strict_mode {
        // TS `resolveJsonSchemaStrictSampling`: strict-capable providers get
        // `true` only if the parameters can actually be converted to the strict
        // subset. An inconvertible schema downgrades to plain sampling for
        // `strict: "prefer"` and only errors for `strict: "require"`.
        match crate::utils::strict_schema::make_strict_json_schema(&tool.parameters) {
            Ok(_) => Ok(Some(true)),
            Err(e) => match strict {
                crate::types::JsonSchemaStrict::Require => Err(format!(
                    "Tool \"{}\" requires JSON-schema constrained sampling, but {e}.",
                    tool.name
                )),
                crate::types::JsonSchemaStrict::Prefer => Ok(None),
            },
        }
    } else {
        match strict {
            crate::types::JsonSchemaStrict::Require => Err(format!(
                "Tool \"{}\" requires JSON-schema constrained sampling, but strict tools are unsupported.",
                tool.name
            )),
            crate::types::JsonSchemaStrict::Prefer => Ok(None),
        }
    }
}

pub(crate) fn resolve_grammar_constrained_sampling(
    tool: &Tool,
    supports_openai_grammar_tools: bool,
) -> Result<Option<GrammarConstrainedSampling>, String> {
    let Some(config) = &tool.constrained_sampling else {
        return Ok(None);
    };
    let crate::types::ConstrainedSamplingConfig::Grammar { variants } = config else {
        return Ok(None);
    };
    if !supports_openai_grammar_tools {
        return Ok(None);
    }
    let lark = variants
        .openai_lark
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let regex = variants
        .openai_regex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (format, definition) = match (lark, regex) {
        (Some(l), _) => ("lark", l.to_string()),
        (None, Some(r)) => ("regex", r.to_string()),
        (None, None) => {
            return Err(format!(
                "Tool \"{}\" cannot use grammar constrained sampling: no supported grammar variant was provided.",
                tool.name
            ));
        }
    };
    let input_property = infer_grammar_input_property(tool)?;
    Ok(Some(GrammarConstrainedSampling {
        format,
        definition,
        input_property,
    }))
}

// ============================================================================
// Deferred tools (match TS `splitDeferredTools`)
// ============================================================================

/// Map of grammar-constrained tool name -> input property (match TS
/// `createGrammarToolInputProperties`).
pub(crate) fn grammar_tool_input_properties(
    context: &Context,
    supports_openai_grammar_tools: bool,
) -> std::collections::HashMap<String, String> {
    let mut properties: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // The declarations live in the transcript (TS `getDeclaredTools`).
    let tools =
        crate::utils::transcript::declared_tools_for(&context.messages, context.tools.as_deref());
    for tool in &tools {
        if let Ok(Some(grammar)) =
            resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)
        {
            properties.insert(tool.name.clone(), grammar.input_property);
        }
    }
    properties
}

/// Per-streaming-slot scratch state for a grammar-constrained custom tool call
/// (match TS `StreamingToolCall.customInput`).
pub(crate) struct CustomToolCallStream {
    pub(crate) property: String,
    pub(crate) buffer: GrammarToolInputJsonBuffer,
}

/// Read the current input value out of a custom tool call's arguments
/// (match TS `getCustomToolCallInput`).
pub(crate) fn get_custom_tool_call_input(arguments: &serde_json::Value, property: &str) -> String {
    if property.is_empty() {
        return String::new();
    }
    arguments
        .get(property)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

/// Append a JSON delta to a custom tool call's buffered input and update the
/// block's arguments in place (match TS `appendCustomToolCallInput`).
pub(crate) fn append_custom_tool_call_input(
    slot: &mut CustomToolCallStream,
    arguments: &mut serde_json::Value,
    next_input: String,
    close: bool,
) -> Result<Option<String>, String> {
    let delta =
        append_grammar_tool_input_json_delta(&mut slot.buffer, &slot.property, &next_input, close)?;
    let property = slot.property.clone();
    if let Value::Object(map) = arguments {
        map.insert(property, Value::String(next_input));
    }
    Ok(delta)
}

fn convert_responses_tools(
    tools: &[Tool],
    supports_strict_mode: bool,
    supports_openai_grammar_tools: bool,
    defer_loading: bool,
) -> Result<Vec<Value>, String> {
    let mut result = Vec::new();
    for tool in tools {
        // Grammar-constrained tools become custom tools with a grammar format.
        if let Some(grammar) =
            resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)?
        {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("custom"));
            obj.insert("name".into(), json!(tool.name));
            obj.insert("description".into(), json!(tool.description));
            obj.insert(
                "format".into(),
                json!({
                    "type": grammar.format,
                    "syntax": grammar.format,
                    "definition": grammar.definition,
                }),
            );
            if defer_loading {
                obj.insert("defer_loading".into(), json!(true));
            }
            result.push(Value::Object(obj));
            continue;
        }
        let strict = resolve_json_schema_strict_sampling(tool, supports_strict_mode)?;
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("function"));
        obj.insert("name".into(), json!(tool.name));
        obj.insert("description".into(), json!(tool.description));
        // TS 0.84.2: strict tools get provider-compatible closed-object
        // schemas (every property required, optional non-nullable widened to
        // nullable) while the original tool definition stays untouched.
        obj.insert(
            "parameters".into(),
            crate::utils::strict_schema::get_json_schema_tool_parameters(&tool.parameters, strict)?,
        );
        if defer_loading {
            obj.insert("defer_loading".into(), json!(true));
        }
        if let Some(s) = strict {
            obj.insert("strict".into(), json!(s));
        } else if supports_strict_mode {
            obj.insert("strict".into(), json!(false));
        }
        result.push(Value::Object(obj));
    }
    Ok(result)
}

// ============================================================================
// SSE parsing
// ============================================================================

#[cfg(test)]
fn parse_responses_sse_chunk(line: &str) -> Option<Value> {
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    let data = line
        .strip_prefix("data: ")
        .or_else(|| line.strip_prefix("data:"))?;
    if data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}

#[cfg(test)]
fn parse_responses_sse_body(body: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(body);
    text.lines().filter_map(parse_responses_sse_chunk).collect()
}

// ============================================================================
// Stream processing
// ============================================================================

enum OutputSlot {
    Thinking {
        content_index: usize,
    },
    Text {
        content_index: usize,
    },
    ToolCall {
        content_index: usize,
        partial_json: Option<String>,
        custom_input: Option<CustomToolCallStream>,
    },
}

fn get_slot(
    output_slots: &HashMap<usize, OutputSlot>,
    output_index: usize,
    kind: &str,
) -> Option<usize> {
    match (output_slots.get(&output_index), kind) {
        (Some(OutputSlot::Thinking { content_index }), "thinking") => Some(*content_index),
        (Some(OutputSlot::Text { content_index }), "text") => Some(*content_index),
        (Some(OutputSlot::ToolCall { content_index, .. }), "toolCall") => Some(*content_index),
        _ => None,
    }
}

fn create_slot(
    output_index: usize,
    item: &Value,
    output: &mut crate::types::SharedPartial,
    output_slots: &mut HashMap<usize, OutputSlot>,
    grammar_properties: &std::collections::HashMap<String, String>,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
) {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    match item_type {
        "reasoning" => {
            output.content.push(ContentBlock::Thinking {
                thinking: String::new(),
                thinking_signature: None,
                redacted: None,
            });
            let content_index = output.content.len() - 1;
            output_slots.insert(output_index, OutputSlot::Thinking { content_index });
            let _ = tx.send(AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: output.arc(),
            });
        }
        "message" => {
            output.content.push(ContentBlock::text(""));
            let content_index = output.content.len() - 1;
            output_slots.insert(output_index, OutputSlot::Text { content_index });
            let _ = tx.send(AssistantMessageEvent::TextStart {
                content_index,
                partial: output.arc(),
            });
        }
        "function_call" => {
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
            let block = crate::types::ToolCall::new(
                format!("{call_id}|{item_id}"),
                name.to_string(),
                parse_streaming_json(Some(arguments)),
            );
            output.content.push(ContentBlock::ToolCall {
                id: block.id.clone(),
                name: block.name.clone(),
                arguments: block.arguments.clone(),
                thought_signature: None,
                namespace: None,
            });
            let content_index = output.content.len() - 1;
            output_slots.insert(
                output_index,
                OutputSlot::ToolCall {
                    content_index,
                    partial_json: Some(arguments.to_string()),
                    custom_input: None,
                },
            );
            let _ = tx.send(AssistantMessageEvent::ToolCallStart {
                content_index,
                partial: output.arc(),
            });
        }
        "custom_tool_call" => {
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let input = item.get("input").and_then(Value::as_str).unwrap_or("");
            let property = grammar_properties
                .get(name)
                .cloned()
                .unwrap_or_else(|| "input".to_string());
            let mut arguments_map = serde_json::Map::new();
            arguments_map.insert(property.clone(), Value::String(input.to_string()));
            let block = crate::types::ToolCall::new(
                format!("{call_id}|{item_id}"),
                name.to_string(),
                Value::Object(arguments_map),
            );
            output.content.push(ContentBlock::ToolCall {
                id: block.id.clone(),
                name: block.name.clone(),
                arguments: block.arguments.clone(),
                thought_signature: None,
                namespace: None,
            });
            let content_index = output.content.len() - 1;
            output_slots.insert(
                output_index,
                OutputSlot::ToolCall {
                    content_index,
                    partial_json: None,
                    custom_input: Some(CustomToolCallStream {
                        property,
                        buffer: GrammarToolInputJsonBuffer::default(),
                    }),
                },
            );
            let _ = tx.send(AssistantMessageEvent::ToolCallStart {
                content_index,
                partial: output.arc(),
            });
        }
        _ => {}
    }
}

fn map_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> (StopReason, Option<String>) {
    match status {
        None => (StopReason::Stop, None),
        Some("completed") => (StopReason::Stop, None),
        Some("incomplete") => {
            if incomplete_reason == Some("max_output_tokens") {
                (StopReason::Length, None)
            } else {
                (
                    StopReason::Error,
                    Some(
                        incomplete_reason
                            .map(|r| format!("Response incomplete: {r}"))
                            .unwrap_or_else(|| {
                                "Response incomplete without a provider reason".to_string()
                            }),
                    ),
                )
            }
        }
        Some("failed") | Some("cancelled") => (StopReason::Error, None),
        Some("in_progress") | Some("queued") => (StopReason::Stop, None),
        // TS 0.83 (#7272): unmapped terminal reasons surface as provider
        // errors instead of panicking the stream task.
        other => (
            StopReason::Error,
            Some(format!("Unhandled stop reason: {other:?}")),
        ),
    }
}

fn finalize_response(
    response: &Value,
    output: &mut crate::types::SharedPartial,
    model: &Model,
    reasoning_blocks: &mut HashMap<String, usize>,
    service_tier: Option<&str>,
) {
    // Backfill reasoning signatures from the terminal response output
    // (Azure can omit encrypted_content from output_item.done; pi#6409).
    if let Some(output_items) = response.get("output").and_then(Value::as_array) {
        for item in output_items {
            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                continue;
            }
            let Some(encrypted) = item.get("encrypted_content").and_then(Value::as_str) else {
                continue;
            };
            let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(&content_index) = reasoning_blocks.get(item_id) {
                if let Some(ContentBlock::Thinking {
                    thinking_signature: Some(sig),
                    ..
                }) = output.content.get_mut(content_index)
                {
                    if let Ok(mut stored) = serde_json::from_str::<Value>(sig) {
                        if stored.get("encrypted_content").is_none() {
                            stored["encrypted_content"] = json!(encrypted);
                            *sig = stored.to_string();
                        }
                    }
                }
            }
        }
    }

    if let Some(id) = response.get("id").and_then(Value::as_str) {
        output.response_id = Some(id.to_string());
    }

    if let Some(usage) = response.get("usage") {
        let cached_tokens = usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write_tokens = usage
            .pointer("/input_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let input_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reasoning = usage
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        output.usage = Usage {
            input: input_tokens.saturating_sub(cached_tokens + cache_write_tokens),
            output: output_tokens,
            cache_read: cached_tokens,
            cache_write: cache_write_tokens,
            cache_write_1h: None,
            reasoning: Some(reasoning),
            total_tokens: usage
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cost: crate::types::UsageCost::default(),
        };
    }
    crate::models::calculate_cost(model, &mut output.usage);

    let status = response.get("status").and_then(Value::as_str);
    let incomplete_reason = response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str);
    // rawStopReason: `status` or `status.incompleteReason` (matches TS).
    output.raw_stop_reason = Some(
        incomplete_reason
            .map(|r| format!("{}.{}", status.unwrap_or(""), r))
            .unwrap_or_else(|| status.unwrap_or("").to_string()),
    );
    let (stop_reason, error_message) = map_stop_reason(status, incomplete_reason);
    output.stop_reason = stop_reason;
    if let Some(msg) = error_message {
        output.error_message = Some(msg);
    }
    if output
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolCall { .. }))
        && output.stop_reason == StopReason::Stop
    {
        output.stop_reason = StopReason::ToolUse;
    }
    // Service tier pricing (flex/priority multipliers).
    let response_service_tier = response.get("service_tier").and_then(Value::as_str);
    let effective_tier = response_service_tier.or(service_tier);
    apply_service_tier_pricing(&mut output.usage, &model.id, effective_tier);
}

/// Test-only convenience wrapper: the production path calls
/// [`process_responses_stream_with_idle`] directly with the resolved idle
/// timeout. Kept so existing tests can drive the stream without one.
#[cfg(test)]
async fn process_responses_stream<S>(
    events: S,
    output: &mut crate::types::SharedPartial,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
    model: &Model,
    service_tier: Option<&str>,
    grammar_properties: &std::collections::HashMap<String, String>,
    signal: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(), String>
where
    S: futures::Stream<Item = Result<Option<Value>, String>> + Unpin,
{
    process_responses_stream_with_idle(
        events,
        output,
        tx,
        model,
        service_tier,
        grammar_properties,
        signal,
        None,
    )
    .await
}

async fn process_responses_stream_with_idle<S>(
    events: S,
    output: &mut crate::types::SharedPartial,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
    model: &Model,
    service_tier: Option<&str>,
    grammar_properties: &std::collections::HashMap<String, String>,
    signal: Option<tokio::sync::watch::Receiver<bool>>,
    idle_timeout: Option<std::time::Duration>,
) -> Result<(), String>
where
    S: futures::Stream<Item = Result<Option<Value>, String>> + Unpin,
{
    use futures::StreamExt;
    let mut saw_terminal = false;
    let mut output_slots: HashMap<usize, OutputSlot> = HashMap::new();
    let mut reasoning_blocks: HashMap<String, usize> = HashMap::new();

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

    let mut events = events;
    loop {
        let next = tokio::select! {
            res = crate::utils::idle::with_idle_timeout(events.next(), idle_timeout) => match res {
                Ok(item) => item,
                Err(()) => {
                    output.stop_reason = StopReason::Error;
                    output.error_message = Some(
                        idle_timeout
                            .map(crate::utils::idle::idle_timeout_message)
                            .unwrap_or_else(|| "Request timed out".to_string()),
                    );
                    let _ = tx.send(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: output.snapshot(),
                    });
                    return Ok(());
                }
            },
            _ = &mut abort_fut => {
                output.stop_reason = StopReason::Aborted;
                output.error_message = Some("Request was aborted".to_string());
                let _ = tx.send(AssistantMessageEvent::Error {
                    reason: StopReason::Aborted,
                    error: output.snapshot(),
                });
                return Ok(());
            }
        };
        let Some(item) = next else {
            break;
        };
        let Some(event) = item? else {
            continue;
        };
        let t = event.get("type").and_then(Value::as_str).unwrap_or("");
        match t {
            "response.created" => {
                if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
                    output.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let item = event.get("item").cloned().unwrap_or(Value::Null);
                create_slot(
                    output_index,
                    &item,
                    output,
                    &mut output_slots,
                    grammar_properties,
                    tx,
                );
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(content_index) = get_slot(&output_slots, output_index, "thinking") {
                    if let ContentBlock::Thinking { thinking, .. } =
                        &mut output.content[content_index]
                    {
                        thinking.push_str(delta);
                    }
                    let _ = tx.send(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta: delta.to_string(),
                        partial: output.arc(),
                    });
                }
            }
            "response.reasoning_summary_part.done" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if let Some(content_index) = get_slot(&output_slots, output_index, "thinking") {
                    if let ContentBlock::Thinking { thinking, .. } =
                        &mut output.content[content_index]
                    {
                        thinking.push_str("\n\n");
                    }
                    let _ = tx.send(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta: "\n\n".to_string(),
                        partial: output.arc(),
                    });
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(content_index) = get_slot(&output_slots, output_index, "text") {
                    if let ContentBlock::Text { text, .. } = &mut output.content[content_index] {
                        text.push_str(delta);
                    }
                    let _ = tx.send(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta: delta.to_string(),
                        partial: output.arc(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(content_index) = get_slot(&output_slots, output_index, "toolCall") {
                    if let Some(OutputSlot::ToolCall {
                        partial_json: Some(pj),
                        ..
                    }) = output_slots.get_mut(&output_index)
                    {
                        pj.push_str(delta);
                    }
                    if let ContentBlock::ToolCall { arguments, .. } =
                        &mut output.content[content_index]
                    {
                        *arguments =
                            parse_streaming_json(output_slots.get(&output_index).and_then(|s| {
                                match s {
                                    OutputSlot::ToolCall { partial_json, .. } => {
                                        partial_json.as_deref()
                                    }
                                    _ => None,
                                }
                            }));
                    }
                    let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta: delta.to_string(),
                        partial: output.arc(),
                    });
                }
            }
            "response.function_call_arguments.done" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let arguments = event.get("arguments").and_then(Value::as_str).unwrap_or("");
                if let Some(content_index) = get_slot(&output_slots, output_index, "toolCall") {
                    let previous = output_slots
                        .get(&output_index)
                        .and_then(|s| match s {
                            OutputSlot::ToolCall { partial_json, .. } => partial_json.clone(),
                            _ => None,
                        })
                        .unwrap_or_default();
                    if let Some(OutputSlot::ToolCall { partial_json, .. }) =
                        output_slots.get_mut(&output_index)
                    {
                        *partial_json = Some(arguments.to_string());
                    }
                    if let ContentBlock::ToolCall {
                        arguments: args, ..
                    } = &mut output.content[content_index]
                    {
                        *args = parse_streaming_json(Some(arguments));
                    }
                    if arguments.starts_with(&previous) {
                        let delta = &arguments[previous.len()..];
                        if !delta.is_empty() {
                            let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                                content_index,
                                delta: delta.to_string(),
                                partial: output.arc(),
                            });
                        }
                    }
                }
            }
            "response.custom_tool_call_input.delta" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut emitted: Option<(usize, String)> = None;
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    custom_input: Some(ci),
                    ..
                }) = output_slots.get_mut(&output_index)
                {
                    let cidx = *content_index;
                    if let ContentBlock::ToolCall { arguments, .. } = &mut output.content[cidx] {
                        let current = get_custom_tool_call_input(arguments, &ci.property);
                        let next_input = format!("{current}{delta}");
                        if let Ok(Some(d)) =
                            append_custom_tool_call_input(ci, arguments, next_input, false)
                        {
                            emitted = Some((cidx, d));
                        }
                    }
                }
                if let Some((content_index, d)) = emitted {
                    let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta: d,
                        partial: output.arc(),
                    });
                }
            }
            "response.custom_tool_call_input.done" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let input = event
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut emitted: Option<(usize, String)> = None;
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    custom_input: Some(ci),
                    ..
                }) = output_slots.get_mut(&output_index)
                {
                    let cidx = *content_index;
                    if let ContentBlock::ToolCall { arguments, .. } = &mut output.content[cidx] {
                        if let Ok(Some(d)) =
                            append_custom_tool_call_input(ci, arguments, input, true)
                        {
                            emitted = Some((cidx, d));
                        }
                    }
                }
                if let Some((content_index, d)) = emitted {
                    let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta: d,
                        partial: output.arc(),
                    });
                }
            }
            "response.output_item.done" => {
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let item = event.get("item").cloned().unwrap_or(Value::Null);
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                match item_type {
                    "reasoning" => {
                        if let Some(content_index) =
                            get_slot(&output_slots, output_index, "thinking")
                        {
                            let summary_text = item
                                .get("summary")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|s| s.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n\n")
                                })
                                .unwrap_or_default();
                            let content_text = item
                                .get("content")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n\n")
                                })
                                .unwrap_or_default();
                            if let ContentBlock::Thinking {
                                thinking,
                                thinking_signature,
                                ..
                            } = &mut output.content[content_index]
                            {
                                // v0.87.1: `summaryText || contentText ||
                                // slot.block.thinking` — prefer the summary,
                                // never concatenate both.
                                if !summary_text.is_empty() {
                                    *thinking = summary_text;
                                } else if !content_text.is_empty() {
                                    *thinking = content_text;
                                }
                                *thinking_signature = Some(item.to_string());
                            }
                            if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                                reasoning_blocks.insert(item_id.to_string(), content_index);
                            }
                            let content = match &output.content[content_index] {
                                ContentBlock::Thinking { thinking, .. } => thinking.clone(),
                                _ => String::new(),
                            };
                            let _ = tx.send(AssistantMessageEvent::ThinkingEnd {
                                content_index,
                                content,
                                partial: output.arc(),
                            });
                            output_slots.remove(&output_index);
                        }
                    }
                    "message" => {
                        if let Some(content_index) = get_slot(&output_slots, output_index, "text") {
                            let text = item
                                .get("content")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|c| {
                                            let t =
                                                c.get("type").and_then(Value::as_str).unwrap_or("");
                                            if t == "output_text" {
                                                c.get("text").and_then(Value::as_str)
                                            } else if t == "refusal" {
                                                c.get("refusal").and_then(Value::as_str)
                                            } else {
                                                None
                                            }
                                        })
                                        .collect::<Vec<_>>()
                                        .join("")
                                })
                                .unwrap_or_default();
                            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            let phase = item.get("phase").and_then(Value::as_str);
                            if let ContentBlock::Text {
                                text: tb,
                                text_signature,
                                ..
                            } = &mut output.content[content_index]
                            {
                                *tb = text.clone();
                                *text_signature = Some(encode_text_signature_v1(item_id, phase));
                            }
                            let _ = tx.send(AssistantMessageEvent::TextEnd {
                                content_index,
                                content: text,
                                partial: output.arc(),
                            });
                            output_slots.remove(&output_index);
                        }
                    }
                    "function_call" => {
                        if let Some(content_index) =
                            get_slot(&output_slots, output_index, "toolCall")
                        {
                            let arguments =
                                item.get("arguments").and_then(Value::as_str).unwrap_or("");
                            if let ContentBlock::ToolCall {
                                arguments: args, ..
                            } = &mut output.content[content_index]
                            {
                                *args = parse_streaming_json(Some(arguments));
                            }
                            // TS 0.84.2 (#7709): preserve the namespace for
                            // calls to dynamically loaded / namespaced tools.
                            if let Some(ns) = item.get("namespace").and_then(Value::as_str) {
                                if let ContentBlock::ToolCall { namespace, .. } =
                                    &mut output.content[content_index]
                                {
                                    *namespace = Some(ns.to_string());
                                }
                            }
                            if let Some(OutputSlot::ToolCall { partial_json, .. }) =
                                output_slots.get_mut(&output_index)
                            {
                                *partial_json = None;
                            }
                            let tool_call = match &output.content[content_index] {
                                ContentBlock::ToolCall {
                                    id,
                                    name,
                                    arguments,
                                    ..
                                } => crate::types::ToolCall::new(
                                    id.clone(),
                                    name.clone(),
                                    arguments.clone(),
                                ),
                                _ => continue,
                            };
                            let _ = tx.send(AssistantMessageEvent::ToolCallEnd {
                                content_index,
                                tool_call,
                                partial: output.arc(),
                            });
                            output_slots.remove(&output_index);
                        }
                    }
                    "custom_tool_call" => {
                        if let Some(content_index) =
                            get_slot(&output_slots, output_index, "toolCall")
                        {
                            let mut has_custom_input = false;
                            if let Some(OutputSlot::ToolCall {
                                custom_input: Some(ci),
                                ..
                            }) = output_slots.get_mut(&output_index)
                            {
                                has_custom_input = true;
                                let delta = if let ContentBlock::ToolCall { arguments, .. } =
                                    &mut output.content[content_index]
                                {
                                    let input = item
                                        .get("input")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                        .unwrap_or_else(|| {
                                            get_custom_tool_call_input(arguments, &ci.property)
                                        });
                                    append_custom_tool_call_input(ci, arguments, input, true)
                                        .ok()
                                        .flatten()
                                } else {
                                    None
                                };
                                // v0.87.1 emits the closing custom-tool delta
                                // (`pushToolCallDelta`), it is not discarded.
                                if let Some(delta) = delta.filter(|delta| !delta.is_empty()) {
                                    let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                                        content_index,
                                        delta,
                                        partial: output.arc(),
                                    });
                                }
                            }
                            if has_custom_input {
                                if let Some(OutputSlot::ToolCall { custom_input, .. }) =
                                    output_slots.get_mut(&output_index)
                                {
                                    *custom_input = None;
                                }
                                // TS 0.84.2 (#7709): preserve the namespace.
                                if let Some(ns) = item.get("namespace").and_then(Value::as_str) {
                                    if let ContentBlock::ToolCall { namespace, .. } =
                                        &mut output.content[content_index]
                                    {
                                        *namespace = Some(ns.to_string());
                                    }
                                }
                                let tool_call = match &output.content[content_index] {
                                    ContentBlock::ToolCall {
                                        id,
                                        name,
                                        arguments,
                                        ..
                                    } => crate::types::ToolCall::new(
                                        id.clone(),
                                        name.clone(),
                                        arguments.clone(),
                                    ),
                                    _ => continue,
                                };
                                let _ = tx.send(AssistantMessageEvent::ToolCallEnd {
                                    content_index,
                                    tool_call,
                                    partial: output.arc(),
                                });
                                output_slots.remove(&output_index);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                saw_terminal = true;
                let response = event.get("response").cloned().unwrap_or(Value::Null);
                // Preserve the Codex terminal `end_turn` signal for
                // diagnostics (TS 0.84.2: `AssistantMessage.endTurn`); it
                // does not affect agent control flow.
                if let Some(Value::Bool(end_turn)) = response.get("end_turn") {
                    output.end_turn = Some(*end_turn);
                }
                finalize_response(
                    &response,
                    output,
                    model,
                    &mut reasoning_blocks,
                    service_tier,
                );
            }
            "response.failed" => {
                let response = event.get("response").cloned().unwrap_or(Value::Null);
                let error = response.get("error").cloned().unwrap_or(Value::Null);
                let details = response
                    .get("incomplete_details")
                    .cloned()
                    .unwrap_or(Value::Null);
                let msg = if !error.is_null() {
                    let code = error
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message");
                    format!("{code}: {message}")
                } else if let Some(reason) = details.get("reason").and_then(Value::as_str) {
                    format!("incomplete: {reason}")
                } else {
                    "Unknown error (no error details in response)".to_string()
                };
                return Err(msg);
            }
            "error" => {
                let code = event.get("code").and_then(Value::as_str).unwrap_or("");
                let message = event.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(format!("Error Code {code}: {message}"));
            }
            _ => {}
        }
    }

    // If the stream ended but an abort was requested, mark as aborted
    // (matching TS `signal.aborted ? "aborted" : "error"`).
    if let Some(ref rx) = signal {
        if *rx.borrow() {
            output.stop_reason = StopReason::Aborted;
            output.error_message = Some("Request was aborted".to_string());
            let _ = tx.send(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: output.snapshot(),
            });
            return Ok(());
        }
    }
    if !saw_terminal {
        return Err("OpenAI Responses stream ended before a terminal response event".into());
    }
    Ok(())
}

// ============================================================================
// Stream entry points
// ============================================================================

fn build_request_body(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let compat = get_compat(model);
    // Deferred loading is enabled when either loading mode is supported; tool
    // changes are then anchored on the system messages that declared them
    // (TS `resolveTranscriptTools` + `appendSystemToolAdditions`).
    let deferred_loading_enabled = compat.supports_additional_tools.unwrap_or(false)
        || compat.supports_tool_search.unwrap_or(false);
    // The request-level list is the initial `toolsAdded` when additions anchor
    // it, else the current tool list (TS `resolveTranscriptTools`). The
    // shorthand fills in when the transcript was collapsed.
    let (request_tools, anchors_additions) = crate::utils::transcript::resolve_transcript_tools_for(
        &context.messages,
        deferred_loading_enabled,
        context.tools.as_deref(),
    );
    // 对齐 TS convertResponsesMessages：先 transformMessages 再转换。
    let transformed = crate::utils::transform::transform_messages(
        &context.messages,
        model,
        &|id: &str, m: &Model, p: &str, a: &str| normalize_tool_call_id(id, m, p, a),
    );
    let transformed_context = Context {
        system_prompt: context.system_prompt.clone(),
        messages: transformed,
        tools: context.tools.clone(),
    };
    let messages = convert_responses_messages_inner(
        model,
        &transformed_context,
        anchors_additions,
        &compat,
        compat.supports_mid_convo_system_messages.unwrap_or(false),
    )?;
    let tools = if request_tools.is_empty() {
        None
    } else {
        Some(convert_responses_tools(
            &request_tools,
            compat_supports_strict_mode(&compat),
            compat.supports_openai_grammar_tools.unwrap_or(false),
            false,
        )?)
    };

    let cache_retention = options
        .and_then(|o| o.cache_retention.clone())
        .unwrap_or(CacheRetention::Short);
    let session_id = options.and_then(|o| o.session_id.clone());
    let prompt_cache_key = if cache_retention == CacheRetention::None {
        None
    } else {
        session_id.map(|s| {
            let chars: Vec<char> = s.chars().collect();
            if chars.len() > OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH {
                chars[..OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH].iter().collect()
            } else {
                s
            }
        })
    };
    let prompt_cache_retention = if cache_retention == CacheRetention::Long
        && compat_supports_long_cache_retention(&compat)
    {
        Some("24h")
    } else {
        None
    };

    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), json!(model.id));
    body.insert("input".to_string(), json!(messages));
    body.insert("stream".to_string(), json!(true));
    body.insert("store".to_string(), json!(false));
    if let Some(key) = prompt_cache_key {
        body.insert("prompt_cache_key".to_string(), json!(key));
    }
    if let Some(ret) = prompt_cache_retention {
        body.insert("prompt_cache_retention".to_string(), json!(ret));
    }

    if let Some(mt) = options.and_then(|o| o.max_tokens) {
        // TS #8941: some Codex-protocol gateways reject `max_output_tokens`.
        if compat.supports_max_output_tokens.unwrap_or(true) {
            body.insert(
                "max_output_tokens".to_string(),
                json!(mt.max(OPENAI_RESPONSES_MIN_OUTPUT_TOKENS)),
            );
        }
    }
    if let Some(t) = options.and_then(|o| o.temperature) {
        body.insert("temperature".to_string(), json!(t));
    }
    if let Some(st) = options.and_then(|o| o.service_tier.as_ref()) {
        body.insert("service_tier".to_string(), json!(st));
    }
    if let Some(ref t) = tools {
        body.insert("tools".to_string(), serde_json::to_value(t)?);
    }
    if let Some(ref tc) = options.and_then(|o| o.tool_choice.as_ref()) {
        body.insert("tool_choice".to_string(), serde_json::to_value(tc)?);
    }

    if model.reasoning {
        match options.and_then(|o| o.reasoning_effort.as_deref()) {
            Some(requested) => {
                // Map through `thinkingLevelMap`, falling back to the
                // requested level (v0.87.1 `?? options.reasoningEffort`).
                let effort = model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|map| map.get(requested).cloned().flatten())
                    .unwrap_or_else(|| requested.to_string());
                body.insert(
                    "reasoning".to_string(),
                    json!({ "effort": effort, "summary": "auto" }),
                );
                body.insert(
                    "include".to_string(),
                    json!(["reasoning.encrypted_content"]),
                );
            }
            None => {
                // No effort requested: explicitly disable reasoning unless the
                // provider or the model's `off` mapping opts out.
                let off_is_null = model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|map| map.get("off"))
                    .is_some_and(Option::is_none);
                if model.provider != "github-copilot" && !off_is_null {
                    let effort = model
                        .thinking_level_map
                        .as_ref()
                        .and_then(|map| map.get("off").cloned().flatten())
                        .unwrap_or_else(|| "none".to_string());
                    body.insert("reasoning".to_string(), json!({ "effort": effort }));
                }
            }
        }
    }

    // Last so custom keys override the named request fields (TS
    // `Object.assign(params, options.samplingParams)`).
    if let Some(sp) = options.and_then(|o| o.sampling_params.as_ref()) {
        for (k, v) in sp {
            body.insert(k.clone(), v.clone());
        }
    }

    Ok(Value::Object(body))
}

/// Stream a completion from the `OpenAI` Responses API.
#[must_use]
pub fn stream_openai_responses(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> AssistantMessageEventStream {
    let model = model.clone();
    let supports_mid_convo = get_compat(&model)
        .supports_mid_convo_system_messages
        .unwrap_or(false);
    let context = if supports_mid_convo {
        context.clone()
    } else {
        context.collapsed()
    };
    stream_openai_responses_common(model, context, options.cloned())
}
/// Owned-context variant used by the agent loop.
#[must_use]
pub fn stream_openai_responses_owned(
    model: Model,
    context: Context,
    options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    let supports_mid_convo = get_compat(&model)
        .supports_mid_convo_system_messages
        .unwrap_or(false);
    let context = if supports_mid_convo {
        context
    } else {
        context.into_collapsed()
    };
    stream_openai_responses_common(model, context, options)
}
fn stream_openai_responses_common(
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
        let result = stream_openai_responses_inner(
            &model,
            &context,
            owned_options.as_ref(),
            api_key.as_deref(),
            &tx,
        )
        .await;
        if let Err(e) = result {
            // An abort before the request was built/streamed is still an abort:
            // TS wraps the whole stream attempt in one try/catch and sets
            // `stopReason = signal.aborted ? "aborted" : "error"`, so the
            // pre-request abort check must mark `Aborted` too (matching
            // `stream_pi_messages_common`).
            let aborted = owned_options
                .as_ref()
                .and_then(|o| o.signal.as_ref())
                .map(|rx| *rx.borrow())
                .unwrap_or(false);
            let reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            let _ = tx.send(AssistantMessageEvent::Error {
                reason: reason.clone(),
                error: AssistantMessage {
                    provider_thinking_level: None,
                    content: vec![],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: reason,
                    error_message: Some(e.to_string()),
                    raw_stop_reason: None,
                    end_turn: None,
                    timestamp: chrono::Utc::now().timestamp_millis(),

                    deferred: None,
                },
            });
        }
    });

    AssistantMessageEventStream::from_receiver(rx)
}

async fn stream_openai_responses_inner(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
    api_key: Option<&str>,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let api_key = api_key.filter(|k| !k.is_empty());
    let signal = options.and_then(|o| o.signal.clone());

    if let Some(ref rx) = signal {
        if *rx.borrow() {
            return Err("Request was aborted".into());
        }
    }

    let request_body = build_request_body(model, context, options)?;
    // Allow extensions to modify the request payload (match TS `onPayload`).
    let request_body = if let Some(on_payload) = options.and_then(|o| o.on_payload.as_ref()) {
        match on_payload(request_body).await {
            Some(modified) => modified,
            None => return Err("Request cancelled by extension".into()),
        }
    } else {
        request_body
    };
    // Per-request HTTP client injection (TS per-request `fetch`).
    let http_client = options
        .and_then(|o| o.http_client.clone())
        .unwrap_or_else(|| std::sync::Arc::new(HttpClient::new()));
    let url = format!("{}/responses", model.base_url.trim_end_matches('/'));

    // Build request headers (match TS createClient): auth, session affinity,
    // and GitHub Copilot dynamic headers.
    let mut headers: Vec<(String, String)> =
        vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(key) = api_key {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
    }
    // Static catalog headers (match TS createClient `model.headers`).
    if let Some(model_headers) = &model.headers {
        for (key, value) in model_headers {
            headers.push((key.clone(), value.clone()));
        }
    }
    let cache_retention = options
        .and_then(|o| o.cache_retention.clone())
        .unwrap_or(CacheRetention::Short);
    if cache_retention != CacheRetention::None {
        if let Some(session_id) = options.and_then(|o| o.session_id.clone()) {
            let compat = get_compat(model);
            match compat_session_affinity_format(model, &compat) {
                SessionAffinityFormat::Openrouter => {
                    headers.push(("x-session-id".to_string(), session_id));
                }
                SessionAffinityFormat::Openai => {
                    headers.push(("session_id".to_string(), session_id.clone()));
                    headers.push(("x-client-request-id".to_string(), session_id));
                }
                SessionAffinityFormat::OpenaiNosession => {
                    headers.push(("x-client-request-id".to_string(), session_id));
                }
            }
        }
    }
    if model.provider == "github-copilot" {
        headers.extend(build_copilot_dynamic_headers(&context.messages));
    }
    // Request-scoped headers override the above (match TS `optionsHeaders`,
    // merged last) — carries provider-attribution headers.
    if let Some(option_headers) = options.and_then(|o| o.headers.as_ref()) {
        for (key, value) in option_headers {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(key));
            headers.push((key.clone(), value.clone()));
        }
    }
    // Extension `before_provider_headers` hook (match TS `transformHeaders`).
    if let Some(on_headers) = options.and_then(|o| o.on_headers.as_ref()) {
        let map: std::collections::HashMap<String, String> = headers.into_iter().collect();
        headers = on_headers(map).await.into_iter().collect();
    }

    let request = {
        let mut req = http_client.post(&url).json(&request_body);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        req
    };
    let response = crate::utils::provider_retry::send_with_retry(
        request.build()?,
        &http_client,
        signal.clone(),
        options.and_then(|o| o.max_retries),
        options.and_then(|o| o.max_retry_delay_ms),
        crate::utils::idle::resolve_idle_timeout(options.and_then(|o| o.timeout_ms)),
        "OpenAI API error",
    )
    .await?;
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
    // Stream the SSE body incrementally (match TS `processResponsesStream`).
    use futures::StreamExt as _;
    let events = crate::utils::sse::sse_events_stream(
        response.bytes_stream().map(|item| item.map(|b| b.to_vec())),
    )
    .map(|item| match item {
        Ok(e) => {
            if e.data.is_empty() || e.data == "[DONE]" {
                Ok(None)
            } else {
                serde_json::from_str::<Value>(&e.data)
                    .map(Some)
                    .map_err(|e| e.to_string())
            }
        }
        Err(e) => Err(e),
    });

    let mut output = crate::types::SharedPartial::new(AssistantMessage {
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
    });

    let _ = tx.send(AssistantMessageEvent::Start {
        partial: output.arc(),
    });

    // Catch stream errors after the body so the partial content/usage is
    // preserved in the emitted `error` event (v0.87.1 catch reuses `output`).
    let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
        let service_tier = options.and_then(|o| o.service_tier.as_deref());
        let compat = get_compat(model);
        let supports_grammar = compat.supports_openai_grammar_tools.unwrap_or(false);
        let grammar_properties = grammar_tool_input_properties(context, supports_grammar);
        process_responses_stream_with_idle(
            events,
            &mut output,
            tx,
            model,
            service_tier,
            &grammar_properties,
            signal,
            crate::utils::idle::resolve_idle_timeout(options.and_then(|o| o.timeout_ms)),
        )
        .await?;

        if output.stop_reason == StopReason::Stop {
            output.stop_reason = StopReason::Stop;
        }

        // v0.87.1 throws for `error`/`pending`; the catch emits an `error` event.
        if matches!(output.stop_reason, StopReason::Error | StopReason::Pending) {
            output.stop_reason = StopReason::Error;
            let _ = tx.send(AssistantMessageEvent::Error {
                reason: StopReason::Error,
                error: output.snapshot(),
            });
        } else {
            let _ = tx.send(AssistantMessageEvent::Done {
                reason: output.stop_reason.clone(),
                message: output.snapshot(),
            });
        }

        Ok(())
    }
    .await;

    if let Err(error) = result {
        let aborted = options
            .and_then(|o| o.signal.as_ref())
            .map(|rx| *rx.borrow())
            .unwrap_or(false);
        output.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        output.error_message = Some(error.to_string());
        let _ = tx.send(AssistantMessageEvent::Error {
            reason: output.stop_reason.clone(),
            error: output.snapshot(),
        });
    }
    Ok(())
}

/// Stream a simple completion from the `OpenAI` Responses API.
pub fn stream_simple_openai_responses(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    // Route through the shared helper (match TS `buildBaseOptions`) so
    // hooks, `http_client`, `sampling_params`, `tool_choice`, `service_tier`,
    // `reasoning_effort` and `thinking_budgets` are preserved.
    let full_opts =
        crate::providers::simple_options::build_base_options(model, context, options, None);
    stream_openai_responses(model, context, Some(&full_opts))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn make_model() -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            api: "openai-responses".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec!["text".into(), "image".into()],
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

    /// TS #8941: `max_output_tokens` is sent by default, and omitted when the
    /// compat flag disables it.
    #[test]
    fn max_output_tokens_respects_compat() {
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        let opts = StreamOptions {
            max_tokens: Some(1024),
            ..Default::default()
        };

        let model = make_model();
        let body = build_request_body(&model, &context, Some(&opts)).unwrap();
        assert_eq!(body["max_output_tokens"], 1024);

        let mut disabled = make_model();
        disabled.compat = Some(crate::types::ModelCompat::OpenAIResponses(
            crate::types::OpenAIResponsesCompat {
                supports_max_output_tokens: Some(false),
                ..Default::default()
            },
        ));
        let body = build_request_body(&disabled, &context, Some(&opts)).unwrap();
        assert!(body.get("max_output_tokens").is_none());
    }

    /// P1-7 native mid-convo: later system messages are sent in place as
    /// instruction-role input items; without native support they are dropped
    /// (the transcript is collapsed into the leading prompt first).
    #[test]
    fn native_system_messages_are_sent_in_place() {
        let model = make_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::System {
                    content: crate::types::SystemContent::Text("base".into()),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: 0,
                },
                Message::User {
                    content: vec![ContentBlock::text("hi")],
                    timestamp: 1,
                },
                Message::System {
                    content: crate::types::SystemContent::Text("update".into()),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: 2,
                },
            ],
            tools: None,
        };
        let items = convert_responses_messages_inner(
            &model,
            &context,
            false,
            &OpenAIResponsesCompat::default(),
            true,
        )
        .unwrap();
        let roles: Vec<&str> = items
            .iter()
            .filter_map(|m| m.get("role").and_then(|r| r.as_str()))
            .collect();
        assert_eq!(roles, vec!["developer", "user", "developer"]);
        assert_eq!(items[0]["content"], "base");
        assert_eq!(items[2]["content"], "update");

        let non_native = convert_responses_messages_inner(
            &model,
            &context,
            false,
            &OpenAIResponsesCompat::default(),
            false,
        )
        .unwrap();
        let roles: Vec<&str> = non_native
            .iter()
            .filter_map(|m| m.get("role").and_then(|r| r.as_str()))
            .collect();
        assert_eq!(roles, vec!["user"]);
    }

    #[test]
    fn test_short_hash_matches_ts() {
        // Deterministic; just verify it is stable and base36.
        let h = short_hash("tool_use_123");
        assert!(!h.is_empty());
        assert!(h.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(short_hash("tool_use_123"), short_hash("tool_use_123"));
    }

    #[test]
    fn test_normalize_id_part() {
        assert_eq!(normalize_id_part("abc123"), "abc123");
        // trailing underscores are trimmed (matches TS normalizeIdPart)
        assert_eq!(normalize_id_part("tool_use:123!"), "tool_use_123");
        let long = "a".repeat(100);
        assert_eq!(normalize_id_part(&long).len(), 64);
    }

    #[test]
    fn test_normalize_tool_call_id() {
        let model = make_model();
        // openai provider: split callId|itemId, ensure fc_ prefix
        let normalized =
            normalize_tool_call_id("call_1|item_1", &model, "openai", "openai-responses");
        assert_eq!(normalized, "call_1|fc_item_1");
        // non-openai provider: plain normalize
        let mut m2 = make_model();
        m2.provider = "deepseek".into();
        let normalized2 =
            normalize_tool_call_id("call_1|item_1", &m2, "deepseek", "openai-completions");
        assert_eq!(normalized2, "call_1_item_1");
    }

    #[test]
    fn test_convert_messages_system_and_user() {
        let model = make_model();
        let context = Context {
            system_prompt: Some("You are helpful".into()),
            messages: vec![Message::User {
                content: vec![ContentBlock::text("Hello")],
                timestamp: 0,
            }],
            tools: None,
        };
        let items =
            convert_responses_messages(&model, &context, false, &get_compat(&model)).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["role"], "developer");
        assert_eq!(items[0]["content"], "You are helpful");
        assert_eq!(items[1]["role"], "user");
        assert_eq!(items[1]["content"][0]["type"], "input_text");
    }

    #[test]
    fn test_convert_messages_tool_result() {
        let model = make_model();
        let context = Context {
            system_prompt: None,
            messages: vec![Message::ToolResult {
                tool_call_id: "call_1|fc_item_1".into(),
                tool_name: "read".into(),
                content: vec![ContentBlock::text("file contents")],
                details: None,
                is_error: false,
                usage: None,
                timestamp: 0,
            }],
            tools: None,
        };
        let items =
            convert_responses_messages(&model, &context, false, &get_compat(&model)).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "function_call_output");
        assert_eq!(items[0]["call_id"], "call_1");
        assert_eq!(items[0]["output"], "file contents");
    }

    #[test]
    fn test_parse_sse_body() {
        let body = b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\"}}\n\n";
        let events = parse_responses_sse_body(body);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "response.created");
        assert_eq!(events[1]["type"], "response.completed");
    }

    /// TS 0.84.2: the Codex terminal `end_turn` signal is preserved on
    /// `AssistantMessage.endTurn` for diagnostics (no control-flow effect).
    #[tokio::test]
    async fn test_response_completed_preserves_end_turn() {
        let model = Model {
            id: "gpt-5.5-codex".into(),
            provider: "openai-codex".into(),
            api: "openai-responses".into(),
            ..make_model()
        };
        let mut output = crate::types::SharedPartial::new(AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-responses".into(),
            provider: "openai-codex".into(),
            model: "gpt-5.5-codex".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            deferred: None,
        });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let events = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1"}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Hello"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg_1", "content": [{"type": "output_text", "text": "Hello"}]}}),
            json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "end_turn": true}}),
        ];
        process_responses_stream(
            futures::stream::iter(events.into_iter().map(|v| Ok(Some(v)))),
            &mut output,
            &tx,
            &model,
            None,
            &std::collections::HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(output.end_turn, Some(true), "end_turn must be preserved");
        let _ = rx;
    }

    #[test]
    fn test_cross_provider_tool_call_keeps_fc_item_id() {
        // TS `isDifferentModel` is true only for the same provider+api with a
        // different model. Cross-provider history must keep `fc_*` item ids.
        let model = make_model();
        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant {
                provider_thinking_level: None,
                content: vec![ContentBlock::ToolCall {
                    id: "call_1|fc_item_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                    namespace: None,
                }],
                api: "openai-responses".into(),
                provider: "openrouter".into(),
                model: "some-other-model".into(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 0,
            }],
            tools: None,
        };
        let converted =
            convert_responses_messages(&model, &context, false, &OpenAIResponsesCompat::default())
                .unwrap();
        let call = converted
            .iter()
            .find(|item| item.get("type").and_then(|t| t.as_str()) == Some("function_call"))
            .expect("function_call item");
        assert_eq!(call.get("id").and_then(|v| v.as_str()), Some("fc_item_1"));
    }

    #[test]
    fn test_convert_messages_grammar_custom_tool_call() {
        // Mirrors TS `constrained-sampling.test.ts` "replays grammar calls as
        // custom Responses items": a grammar-constrained tool call replays as
        // `custom_tool_call` (input extracted under the grammar property), and
        // invalid arguments must propagate an error instead of being silently
        // swallowed.
        let mut model = make_model();
        model.compat = Some(crate::types::ModelCompat::OpenAIResponses(
            crate::types::OpenAIResponsesCompat {
                supports_developer_role: None,
                session_affinity_format: None,
                supports_long_cache_retention: None,
                supports_strict_mode: None,
                supports_openai_grammar_tools: Some(true),
                supports_tool_search: None,
                supports_additional_tools: None,
                supports_explicit_prompt_cache_mode: None,
                supports_max_output_tokens: None,
                supports_mid_convo_system_messages: None,
                supports_mid_convo_tool_additions: None,
            },
        ));
        let tool = Tool {
            name: "sample_tool".into(),
            description: "Sample tool".into(),
            parameters: serde_json::json!({
                "type": "object",
                "required": ["payload"],
                "properties": { "payload": { "type": "string" } }
            }),
            constrained_sampling: Some(crate::types::ConstrainedSamplingConfig::Grammar {
                variants: crate::types::GrammarVariants {
                    openai_lark: Some("start: /[a-z]+/".into()),
                    openai_regex: None,
                },
            }),
        };
        let make_context = |arguments: serde_json::Value| Context {
            system_prompt: None,
            messages: vec![
                Message::Assistant {
                    provider_thinking_level: None,
                    content: vec![ContentBlock::ToolCall {
                        id: "call_1|ctc_1".into(),
                        name: "sample_tool".into(),
                        arguments,
                        thought_signature: None,
                        namespace: None,
                    }],
                    api: "openai-responses".into(),
                    provider: "openai".into(),
                    model: "gpt-5".into(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 0,
                },
                Message::ToolResult {
                    tool_call_id: "call_1|ctc_1".into(),
                    tool_name: "sample_tool".into(),
                    content: vec![ContentBlock::text("done")],
                    details: None,
                    is_error: false,
                    usage: None,
                    timestamp: 0,
                },
            ],
            tools: Some(vec![tool.clone()]),
        };

        // Invalid grammar input must error (match TS throw), not send empty input.
        for invalid in [serde_json::json!({}), serde_json::json!({ "payload": 42 })] {
            let ctx = make_context(invalid);
            let err =
                convert_responses_messages(&model, &ctx, false, &get_compat(&model)).unwrap_err();
            assert!(
                err.contains("requires argument \"payload\" to be a string"),
                "unexpected error: {err}"
            );
        }

        // Valid input replays as a custom_tool_call + custom_tool_call_output.
        let ctx = make_context(serde_json::json!({ "payload": "abc" }));
        let items = convert_responses_messages(&model, &ctx, false, &get_compat(&model)).unwrap();
        assert!(items
            .iter()
            .any(|i| i.get("type") == Some(&json!("custom_tool_call"))
                && i.get("call_id") == Some(&json!("call_1"))
                && i.get("id") == Some(&json!("ctc_1"))
                && i.get("name") == Some(&json!("sample_tool"))
                && i.get("input") == Some(&json!("abc"))));
        assert!(items
            .iter()
            .any(|i| i.get("type") == Some(&json!("custom_tool_call_output"))
                && i.get("call_id") == Some(&json!("call_1"))
                && i.get("output") == Some(&json!("done"))));
    }

    #[test]
    fn test_map_stop_reason() {
        assert_eq!(
            map_stop_reason(Some("completed"), None),
            (StopReason::Stop, None)
        );
        assert_eq!(
            map_stop_reason(Some("incomplete"), Some("max_output_tokens")),
            (StopReason::Length, None)
        );
        assert_eq!(
            map_stop_reason(Some("incomplete"), Some("content_filter")),
            (
                StopReason::Error,
                Some("Response incomplete: content_filter".to_string())
            )
        );
        assert_eq!(
            map_stop_reason(Some("failed"), None),
            (StopReason::Error, None)
        );
    }

    #[tokio::test]
    async fn test_process_stream_text() {
        let model = make_model();
        let mut output = crate::types::SharedPartial::new(AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            deferred: None,
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let events = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1"}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Hello"}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": " world"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg_1", "content": [{"type": "output_text", "text": "Hello world"}]}}),
            json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}}),
        ];
        process_responses_stream(
            futures::stream::iter(events.into_iter().map(|v| Ok(Some(v)))),
            &mut output,
            &tx,
            &model,
            None,
            &std::collections::HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(output.stop_reason, StopReason::Stop);
        assert_eq!(output.response_id.as_deref(), Some("resp_1"));
        assert_eq!(output.content.len(), 1);
        match &output.content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "Hello world"),
            _ => panic!("expected text block"),
        }
        // Event sequence from process_responses_stream (the Done event is
        // emitted by the caller after processing): text_start, text_delta x2, text_end.
        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(match ev {
                AssistantMessageEvent::TextStart { .. } => "text_start",
                AssistantMessageEvent::TextDelta { .. } => "text_delta",
                AssistantMessageEvent::TextEnd { .. } => "text_end",
                _ => "other",
            });
        }
        assert_eq!(
            kinds,
            vec!["text_start", "text_delta", "text_delta", "text_end"]
        );
    }

    #[tokio::test]
    async fn test_process_stream_custom_tool_call_input() {
        // Mirrors TS `constrained-sampling.test.ts` "streams custom Responses
        // tool calls as string arguments": a grammar-constrained custom tool
        // call streams its input as JSON deltas, which must be rebuilt
        // append-only (via GrammarToolInputJsonBuffer) and applied to the
        // block's arguments under the grammar property.
        let model = make_model();
        let mut output = crate::types::SharedPartial::new(AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            deferred: None,
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut grammar = std::collections::HashMap::new();
        grammar.insert("sample_tool".to_string(), "payload".to_string());
        let events = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "custom_tool_call", "call_id": "call_1", "id": "ctc_1", "name": "sample_tool", "input": ""}}),
            json!({"type": "response.custom_tool_call_input.delta", "output_index": 0, "item_id": "ctc_1", "delta": "ab"}),
            json!({"type": "response.custom_tool_call_input.done", "output_index": 0, "item_id": "ctc_1", "input": "abc"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "custom_tool_call", "call_id": "call_1", "id": "ctc_1", "name": "sample_tool", "input": "abc"}}),
            json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
        ];
        process_responses_stream(
            futures::stream::iter(events.into_iter().map(|v| Ok(Some(v)))),
            &mut output,
            &tx,
            &model,
            None,
            &grammar,
            None,
        )
        .await
        .unwrap();
        assert_eq!(output.stop_reason, StopReason::ToolUse);
        assert_eq!(output.content.len(), 1);
        match &output.content[0] {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                assert_eq!(id, "call_1|ctc_1");
                assert_eq!(name, "sample_tool");
                assert_eq!(arguments, &json!({ "payload": "abc" }));
            }
            _ => panic!("expected tool call block"),
        }
        // The two toolcall deltas (delta then done) must rebuild `{"payload":"abc"}`.
        let mut delta_json = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let AssistantMessageEvent::ToolCallDelta { delta, .. } = ev {
                delta_json.push_str(&delta);
            }
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&delta_json).unwrap(),
            json!({ "payload": "abc" })
        );
    }

    #[test]
    fn test_grammar_input_delta_append_only() {
        // Mirrors TS "keeps grammar input JSON deltas append-only": escaped
        // JSON fragments must be reconstructed exactly, and once closed the
        // buffer rejects further changes.
        let mut buffer = GrammarToolInputJsonBuffer::default();
        let first = append_grammar_tool_input_json_delta(&mut buffer, "payload", "a\"", false)
            .unwrap()
            .unwrap();
        let second = append_grammar_tool_input_json_delta(&mut buffer, "payload", "a\"\nb", true)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&format!("{first}{second}")).unwrap(),
            json!({ "payload": "a\"\nb" })
        );
        // Closing with the same input yields no further delta.
        assert_eq!(
            append_grammar_tool_input_json_delta(&mut buffer, "payload", "a\"\nb", true).unwrap(),
            None
        );
        // A post-close change is rejected.
        assert!(
            append_grammar_tool_input_json_delta(&mut buffer, "payload", "changed", true).is_err()
        );
    }

    #[test]
    fn test_detect_session_affinity_format() {
        let mut model = make_model();
        assert_eq!(
            detect_session_affinity_format(&model),
            SessionAffinityFormat::Openai
        );
        model.provider = "openrouter".into();
        assert_eq!(
            detect_session_affinity_format(&model),
            SessionAffinityFormat::Openrouter
        );
        model.provider = "openai".into();
        model.base_url = "https://openrouter.ai/api/v1".into();
        assert_eq!(
            detect_session_affinity_format(&model),
            SessionAffinityFormat::Openrouter
        );
    }

    #[test]
    fn test_service_tier_pricing() {
        let mut usage = Usage {
            input: 1000,
            output: 500,
            cache_read: 100,
            cache_write: 50,
            cache_write_1h: None,
            reasoning: None,
            total_tokens: 1650,
            cost: crate::types::UsageCost {
                input: 0.001,
                output: 0.001,
                cache_read: 0.0001,
                cache_write: 0.0002,
                total: 0.0023,
            },
        };
        apply_service_tier_pricing(&mut usage, "gpt-5", Some("flex"));
        assert!((usage.cost.input - 0.0005).abs() < 1e-9);
        assert!((usage.cost.total - 0.00115).abs() < 1e-9);
        // priority on gpt-5.5 is 2.5x
        let mut usage2 = usage.clone();
        apply_service_tier_pricing(&mut usage2, "gpt-5.5", Some("priority"));
        assert!((usage2.cost.input - 0.0005 * 2.5).abs() < 1e-9);
    }

    #[test]
    fn test_finalize_response_raw_stop_reason() {
        let model = make_model();
        let mut output = crate::types::SharedPartial::new(AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            deferred: None,
        });
        let mut reasoning_blocks = HashMap::new();
        let response = json!({
            "id": "resp_1",
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
        });
        finalize_response(&response, &mut output, &model, &mut reasoning_blocks, None);
        assert_eq!(
            output.raw_stop_reason.as_deref(),
            Some("incomplete.max_output_tokens")
        );
        assert_eq!(output.stop_reason, StopReason::Length);
    }

    #[test]
    fn test_is_retryable_provider_error() {
        use crate::utils::provider_retry::{is_retryable_provider_error, ProviderHttpError};
        let mk = |status: Option<u16>| ProviderHttpError::new(status, "err");
        assert!(is_retryable_provider_error(&mk(None)));
        assert!(is_retryable_provider_error(&mk(Some(408))));
        assert!(is_retryable_provider_error(&mk(Some(409))));
        assert!(is_retryable_provider_error(&mk(Some(429))));
        assert!(is_retryable_provider_error(&mk(Some(500))));
        assert!(!is_retryable_provider_error(&mk(Some(400))));
        assert!(!is_retryable_provider_error(&mk(Some(404))));
        // x-should-retry header overrides
        let mut err = crate::utils::provider_retry::ProviderHttpError::new(Some(400), "err");
        err.should_retry = Some("true".to_string());
        assert!(crate::utils::provider_retry::is_retryable_provider_error(
            &err
        ));
        let mut err = crate::utils::provider_retry::ProviderHttpError::new(Some(400), "err");
        err.should_retry = Some("false".to_string());
        assert!(!crate::utils::provider_retry::is_retryable_provider_error(
            &err
        ));
    }

    #[test]
    fn test_get_retry_delay_exponential() {
        use crate::utils::provider_retry::{get_retry_delay_ms, ProviderHttpError};
        let err = ProviderHttpError::new(Some(429), "err");
        // retryIndex 0: 0.5s * jitter(0.75..1.0)
        let d0 = get_retry_delay_ms(&err, 0, None).unwrap();
        assert!((375..=500).contains(&d0), "d0={d0}");
        // retryIndex 3: min(0.5*8, 8) = 4s * jitter
        let d3 = get_retry_delay_ms(&err, 3, None).unwrap();
        assert!((3000..=4000).contains(&d3), "d3={d3}");
        // retryIndex 5: capped at 8s
        let d5 = get_retry_delay_ms(&err, 5, None).unwrap();
        assert!((6000..=8000).contains(&d5), "d5={d5}");
    }

    #[test]
    fn test_get_retry_delay_server_header() {
        use crate::utils::provider_retry::{get_retry_delay_ms, ProviderHttpError};
        let mut err = ProviderHttpError::new(Some(429), "err");
        err.retry_after_ms = Some(1500.0);
        assert_eq!(get_retry_delay_ms(&err, 0, None).unwrap(), 1500);
        // server delay above max fails immediately
        let mut err2 = ProviderHttpError::new(Some(429), "err");
        err2.retry_after_ms = Some(150_000.0);
        assert!(get_retry_delay_ms(&err2, 0, None).is_err());
    }

    #[tokio::test]
    async fn test_process_stream_tool_call() {
        let model = make_model();
        let mut output = crate::types::SharedPartial::new(AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            deferred: None,
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let events = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "function_call", "call_id": "call_1", "id": "fc_1", "name": "read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"path\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "\"/tmp/a\"}"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "function_call", "call_id": "call_1", "id": "fc_1", "name": "read", "arguments": "{\"path\":\"/tmp/a\"}"}}),
            json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}}),
        ];
        process_responses_stream(
            futures::stream::iter(events.into_iter().map(|v| Ok(Some(v)))),
            &mut output,
            &tx,
            &model,
            None,
            &std::collections::HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(output.stop_reason, StopReason::ToolUse);
        assert_eq!(output.content.len(), 1);
        match &output.content[0] {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                assert_eq!(id, "call_1|fc_1");
                assert_eq!(name, "read");
                assert_eq!(arguments["path"], "/tmp/a");
            }
            _ => panic!("expected tool call block"),
        }
    }
    /// TS 0.84.2: when `supportsAdditionalTools` is set, deferred tools are
    /// loaded via a message-anchored `additional_tools` item (preferred over
    /// tool search).
    fn make_tool() -> Tool {
        Tool {
            name: "goal".into(),
            description: "A deferred tool".into(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            constrained_sampling: None,
        }
    }

    #[test]
    fn tool_additions_are_anchored_on_system_messages() {
        // Tool changes are declared where they happened: a system message that
        // adds tools produces the `additional_tools` (or tool-search) item
        // (TS `appendSystemToolAdditions`), not the tool result.
        let model = make_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::System {
                    content: crate::types::SystemContent::Text("prompt".into()),
                    sections: None,
                    tools_added: Some(vec![make_tool()]),
                    tools_removed: None,
                    timestamp: 0,
                },
                Message::User {
                    content: vec![ContentBlock::text("hi")],
                    timestamp: 1,
                },
                Message::System {
                    content: crate::types::SystemContent::Text(String::new()),
                    sections: None,
                    tools_added: Some(vec![make_tool()]),
                    tools_removed: None,
                    timestamp: 2,
                },
            ],
            tools: None,
        };

        // additional-tools mode: the later declaration anchors one item.
        let compat = OpenAIResponsesCompat {
            supports_additional_tools: Some(true),
            supports_mid_convo_system_messages: Some(true),
            ..Default::default()
        };
        let messages = convert_responses_messages(&model, &context, true, &compat).unwrap();
        let additional: Vec<&Value> = messages
            .iter()
            .filter(|m| m.get("type").and_then(Value::as_str) == Some("additional_tools"))
            .collect();
        assert_eq!(
            additional.len(),
            2,
            "one anchored item per declaring system message"
        );
        assert_eq!(additional[0]["role"], "developer");
        let tools = additional[0]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "goal");
        assert!(
            tools[0].get("defer_loading").is_none(),
            "additional_tools mode has no defer_loading marker"
        );

        // Without anchoring the same declarations produce no tool items.
        let messages = convert_responses_messages(&model, &context, false, &compat).unwrap();
        assert!(
            !messages
                .iter()
                .any(|m| m.get("type").and_then(Value::as_str) == Some("additional_tools")),
            "additions only anchor when the resolver says so"
        );

        // tool-search fallback mode keeps the call + output pair.
        let compat_search = OpenAIResponsesCompat {
            supports_tool_search: Some(true),
            supports_additional_tools: None,
            supports_mid_convo_system_messages: Some(true),
            ..Default::default()
        };
        let messages = convert_responses_messages(&model, &context, true, &compat_search).unwrap();
        let types: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.get("type").and_then(|t| t.as_str()))
            .collect();
        assert!(types.contains(&"tool_search_call"));
        assert!(types.contains(&"tool_search_output"));
    }

    /// Mid-conversation models keep the transcript system messages, so the
    /// request-level tool list must be replayed from the transcript rather than
    /// read from `Context.tools` (TS `resolveTranscriptTools`).
    #[test]
    fn transcript_tools_are_declared_for_mid_convo_models() {
        let model = Model {
            compat: Some(crate::types::ModelCompat::OpenAIResponses(
                OpenAIResponsesCompat {
                    supports_mid_convo_system_messages: Some(true),
                    ..Default::default()
                },
            )),
            ..make_model()
        };
        let context = Context {
            system_prompt: None,
            tools: None,
            messages: vec![
                Message::System {
                    content: crate::types::SystemContent::Text("sys".into()),
                    sections: None,
                    tools_added: Some(vec![Tool {
                        name: "read".into(),
                        description: String::new(),
                        parameters: serde_json::json!({"type": "object"}),
                        constrained_sampling: None,
                    }]),
                    tools_removed: None,
                    timestamp: 0,
                },
                Message::User {
                    content: vec![ContentBlock::text("hi")],
                    timestamp: 1,
                },
            ],
        };

        let body = build_request_body(&model, &context, None).unwrap();
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools must be declared: {body}"))
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["read"]);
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
            id: "gpt-test".to_string(),
            name: "GPT Test".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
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
            // One reasoning delta, then hold the connection open (idle stream).
            let body = concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"r1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"\"}]}}\n\n",
                "data: {\"type\":\"response.reasoning_text.delta\",\"output_index\":0,\"delta\":\"thinking...\"}\n\n",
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
        let mut stream = stream_openai_responses(&model, &context, Some(&opts));

        let mut saw_thinking = false;
        for _ in 0..100 {
            match tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await {
                Ok(Some(AssistantMessageEvent::ThinkingDelta { .. })) => {
                    saw_thinking = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("stream ended before abort"),
                Err(_) => {}
            }
        }
        assert!(saw_thinking, "must receive the thinking delta first");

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
    /// surface as `StopReason::Aborted`. TS wraps the whole stream attempt in
    /// one try/catch and sets `stopReason = signal.aborted ? "aborted" :
    /// "error"`, so the pre-request abort check must not degrade to `Error`
    /// (regression: after a user stop during a tool call the next provider
    /// request recorded `stopReason: "error", errorMessage: "Request was
    /// aborted"` — session 01a22fa4-9f81-7940-8d89-1794caf8c349, 2026-12-01
    /// 06:06:48).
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
        let mut stream = stream_openai_responses(&model, &context, Some(&opts));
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
