//! `OpenAI` Chat Completions API provider.
//!
//! Thin wrapper around the `OpenAI` Chat Completions API using reqwest for HTTP
//! and SSE streaming. Converts between pi-ai types and `OpenAI` API format.
//!
//! Ported from `packages/ai/src/providers/openai-completions.ts`.

use reqwest::Client as HttpClient;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;

use crate::types::{
    AssistantMessage, AssistantMessageEvent, CacheRetention, ContentBlock, Context, Message, Model,
    SimpleStreamOptions, StopReason, StreamOptions, Tool, Usage,
};
use crate::utils::event_stream::AssistantMessageEventStream;

// ============================================================================
// OpenAI-completions compat resolution (match TS `detectCompat` / `getCompat`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct ResolvedOpenAICompletionsCompat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_reasoning_effort: bool,
    pub supports_usage_in_streaming: bool,
    pub supports_finish_reason: bool,
    pub max_tokens_field: String,
    pub requires_tool_result_name: bool,
    pub requires_assistant_after_tool_result: bool,
    pub requires_thinking_as_text: bool,
    pub requires_reasoning_content_on_assistant_messages: bool,
    pub thinking_format: String,
    pub open_router_routing: Option<crate::types::OpenRouterRouting>,
    pub vercel_gateway_routing: Option<crate::types::VercelGatewayRouting>,
    pub chat_template_kwargs: serde_json::Map<String, serde_json::Value>,
    pub chat_template_args: serde_json::Map<String, serde_json::Value>,
    pub zai_tool_stream: bool,
    pub supports_thinking_token_budget: bool,
    pub thinking_token_budget_field: Option<String>,
    pub vllm_priority: Option<u64>,
    pub supports_strict_mode: bool,
    pub supports_openai_grammar_tools: bool,
    pub cache_control_format: Option<String>,
    pub send_session_affinity_headers: bool,
    pub session_affinity_format: String,
    pub supports_long_cache_retention: bool,
    /// Whether the model accepts mid-conversation system messages, and whether
    /// tool additions may anchor the request-level list (TS
    /// `supportsMidConvoSystemMessages` / `supportsMidConvoToolAdditions`).
    pub supports_mid_convo_system_messages: bool,
    pub supports_mid_convo_tool_additions: bool,
}

/// Auto-detect compatibility settings from provider name and baseUrl
/// (match TS `detectCompat`). Explicit `model.compat` overrides these.
fn detect_compat(model: &Model) -> ResolvedOpenAICompletionsCompat {
    let provider = &model.provider;
    let base_url = &model.base_url;

    let is_zai = provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_moonshot = provider == "moonshotai"
        || provider == "moonshotai-cn"
        || base_url.contains("api.moonshot.");
    let is_openrouter = provider == "openrouter" || base_url.contains("openrouter.ai");
    let is_cloudflare_workers_ai =
        provider == "cloudflare-workers-ai" || base_url.contains("api.cloudflare.com");
    let is_cloudflare_ai_gateway =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    // TS 0.84.2: lowercase hostname comparison so uppercase base URLs are
    // still detected ("DeepSeek compatibility detection for base URLs whose
    // hostname contains uppercase letters").
    let is_deepseek = provider == "deepseek" || base_url.to_lowercase().contains("deepseek.com");

    let is_non_standard = is_nvidia
        || provider == "cerebras"
        || base_url.contains("cerebras.ai")
        || provider == "xai"
        || base_url.contains("api.x.ai")
        || is_together
        || base_url.contains("chutes.ai")
        || base_url.contains("deepseek.com")
        || is_zai
        || is_moonshot
        || provider == "opencode"
        || base_url.contains("opencode.ai")
        || is_cloudflare_workers_ai
        || is_cloudflare_ai_gateway
        || is_ant_ling;

    let use_max_tokens = base_url.contains("chutes.ai")
        || is_deepseek
        || is_moonshot
        || is_cloudflare_ai_gateway
        || is_together
        || is_nvidia
        || is_ant_ling
        || is_zai;

    let is_grok = provider == "xai" || base_url.contains("api.x.ai");
    let is_openrouter_developer_role_model =
        is_openrouter && (model.id.starts_with("anthropic/") || model.id.starts_with("openai/"));
    let cache_control_format = if provider == "openrouter" && model.id.starts_with("anthropic/") {
        Some("anthropic".to_string())
    } else {
        None
    };

    let thinking_format = if is_deepseek {
        "deepseek"
    } else if is_zai {
        "zai"
    } else if is_together {
        "together"
    } else if is_ant_ling {
        "ant-ling"
    } else if is_openrouter {
        "openrouter"
    } else {
        "openai"
    };

    ResolvedOpenAICompletionsCompat {
        supports_store: !is_non_standard,
        supports_developer_role: is_openrouter_developer_role_model
            || (!is_non_standard && !is_openrouter),
        supports_reasoning_effort: !is_grok
            && !is_zai
            && !is_moonshot
            && !is_together
            && !is_cloudflare_ai_gateway
            && !is_nvidia
            && !is_ant_ling,
        supports_usage_in_streaming: true,
        supports_finish_reason: true,
        max_tokens_field: if use_max_tokens {
            "max_tokens".to_string()
        } else {
            "max_completion_tokens".to_string()
        },
        requires_tool_result_name: false,
        requires_assistant_after_tool_result: false,
        requires_thinking_as_text: false,
        requires_reasoning_content_on_assistant_messages: is_deepseek,
        thinking_format: thinking_format.to_string(),
        open_router_routing: None,
        vercel_gateway_routing: None,
        chat_template_kwargs: serde_json::Map::new(),
        chat_template_args: serde_json::Map::new(),
        zai_tool_stream: false,
        supports_thinking_token_budget: false,
        thinking_token_budget_field: None,
        vllm_priority: None,
        // TS #9816: OpenAI compatibility alone does not imply strict JSON-schema
        // tool support. The generated catalog enables it explicitly for capable
        // built-in models; unknown/custom endpoints default to non-strict.
        supports_strict_mode: false,
        supports_openai_grammar_tools: false,
        cache_control_format,
        send_session_affinity_headers: false,
        supports_mid_convo_system_messages: false,
        supports_mid_convo_tool_additions: false,
        session_affinity_format: if is_openrouter {
            "openrouter".to_string()
        } else {
            "openai".to_string()
        },
        supports_long_cache_retention: !(is_together
            || is_cloudflare_workers_ai
            || is_cloudflare_ai_gateway
            || is_nvidia
            || is_ant_ling),
    }
}

/// Get resolved compatibility settings for a model: auto-detect from
/// provider/URL, then override with explicit `model.compat`
/// (match TS `getCompat`).
fn get_compat(model: &Model) -> ResolvedOpenAICompletionsCompat {
    let detected = detect_compat(model);
    let Some(compat) = (match &model.compat {
        Some(crate::types::ModelCompat::OpenAICompletions(c)) => Some(c.as_ref()),
        _ => None,
    }) else {
        return detected;
    };

    ResolvedOpenAICompletionsCompat {
        supports_store: compat.supports_store.unwrap_or(detected.supports_store),
        supports_developer_role: compat
            .supports_developer_role
            .unwrap_or(detected.supports_developer_role),
        supports_reasoning_effort: compat
            .supports_reasoning_effort
            .unwrap_or(detected.supports_reasoning_effort),
        supports_usage_in_streaming: compat
            .supports_usage_in_streaming
            .unwrap_or(detected.supports_usage_in_streaming),
        supports_finish_reason: compat
            .supports_finish_reason
            .unwrap_or(detected.supports_finish_reason),
        max_tokens_field: compat
            .max_tokens_field
            .clone()
            .unwrap_or(detected.max_tokens_field),
        requires_tool_result_name: compat
            .requires_tool_result_name
            .unwrap_or(detected.requires_tool_result_name),
        requires_assistant_after_tool_result: compat
            .requires_assistant_after_tool_result
            .unwrap_or(detected.requires_assistant_after_tool_result),
        requires_thinking_as_text: compat
            .requires_thinking_as_text
            .unwrap_or(detected.requires_thinking_as_text),
        requires_reasoning_content_on_assistant_messages: compat
            .requires_reasoning_content_on_assistant_messages
            .unwrap_or(detected.requires_reasoning_content_on_assistant_messages),
        thinking_format: compat
            .thinking_format
            .clone()
            .unwrap_or(detected.thinking_format),
        open_router_routing: compat
            .open_router_routing
            .clone()
            .or(detected.open_router_routing),
        vercel_gateway_routing: compat
            .vercel_gateway_routing
            .clone()
            .or(detected.vercel_gateway_routing),
        chat_template_kwargs: compat
            .chat_template_kwargs
            .clone()
            .unwrap_or(detected.chat_template_kwargs),
        chat_template_args: compat
            .chat_template_args
            .clone()
            .unwrap_or(detected.chat_template_args),
        zai_tool_stream: compat.zai_tool_stream.unwrap_or(detected.zai_tool_stream),
        supports_thinking_token_budget: compat
            .supports_thinking_token_budget
            .unwrap_or(detected.supports_thinking_token_budget),
        thinking_token_budget_field: compat
            .thinking_token_budget_field
            .clone()
            .or(detected.thinking_token_budget_field),
        vllm_priority: compat.vllm_priority.or(detected.vllm_priority),
        supports_strict_mode: compat
            .supports_strict_mode
            .unwrap_or(detected.supports_strict_mode),
        supports_openai_grammar_tools: compat
            .supports_openai_grammar_tools
            .unwrap_or(detected.supports_openai_grammar_tools),
        cache_control_format: compat
            .cache_control_format
            .clone()
            .or(detected.cache_control_format),
        send_session_affinity_headers: compat
            .send_session_affinity_headers
            .unwrap_or(detected.send_session_affinity_headers),
        supports_mid_convo_system_messages: compat
            .supports_mid_convo_system_messages
            .unwrap_or(detected.supports_mid_convo_system_messages),
        supports_mid_convo_tool_additions: compat
            .supports_mid_convo_tool_additions
            .unwrap_or(detected.supports_mid_convo_tool_additions),
        session_affinity_format: compat
            .session_affinity_format
            .clone()
            .unwrap_or(detected.session_affinity_format),
        supports_long_cache_retention: compat
            .supports_long_cache_retention
            .unwrap_or(detected.supports_long_cache_retention),
    }
}

// ============================================================================
// OpenAI API types (request/response)
// ============================================================================

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
struct OpenAIMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAIToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct OpenAIToolCall {
    id: String,
    #[serde(rename = "type")]
    tc_type: String,
    function: OpenAIFunctionCall,
}

#[derive(Debug, Serialize)]
struct OpenAIFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct OpenAITool {
    #[serde(rename = "type")]
    tool_type: String,
    function: OpenAIFunctionDef,
}

#[derive(Debug, Serialize)]
struct OpenAIFunctionDef {
    name: String,
    description: String,
    parameters: Value,
}

#[allow(dead_code)]
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
struct OpenAIRequest {
    model: String,
    messages: Vec<OpenAIMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OpenAITool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptionsFlag>,
}

#[allow(dead_code)]
#[derive(Debug, Serialize)]
struct StreamOptionsFlag {
    include_usage: bool,
}

// ============================================================================
// Message conversion (match TS `convertMessages`)
// ============================================================================

/// Convert pi-ai messages to the OpenAI Chat Completions API format.
/// Normalize a tool call id for cross-provider replay into Chat Completions
/// (match TS `normalizeToolCallId` in openai-completions.ts, #6854).
///
/// OpenAI Responses API generates ids that are 450+ chars with special chars
/// like `|` (format `{call_id}|{item_id}`). Multiple tool calls in the same
/// turn can share `call_id` but differ by `item_id`; Chat Completions requires
/// distinct tool call ids, so we preserve item-level uniqueness.
fn normalize_tool_call_id(id: &str, model: &Model) -> String {
    if id.contains('|') {
        let separator_index = id.find('|').unwrap_or(0);
        let call_id: String = id[..separator_index]
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let item_id: String = id[separator_index + 1..]
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let combined_id = if item_id.is_empty() {
            call_id.clone()
        } else {
            format!("{call_id}_{item_id}")
        };
        if combined_id.len() <= 40 {
            return combined_id;
        }
        let hash = super::openai_responses::short_hash(id);
        let hash = &hash[..hash.len().min(8)];
        let prefix_len = (40usize.saturating_sub(hash.len() + 1)).max(1);
        let prefix: String = call_id.chars().take(prefix_len).collect();
        return format!("{prefix}_{hash}");
    }

    if model.provider == "openai" {
        return id.chars().take(40).collect();
    }
    id.to_string()
}

fn convert_messages(
    model: &Model,
    context: &Context,
    compat: &ResolvedOpenAICompletionsCompat,
    grammar_properties: &std::collections::HashMap<String, String>,
    anchors_additions: bool,
) -> Result<Vec<Value>, String> {
    let mut params: Vec<Value> = Vec::new();

    if let Some(sp) = &context.system_prompt {
        let role = if model.reasoning && compat.supports_developer_role {
            "developer"
        } else {
            "system"
        };
        params.push(json!({ "role": role, "content": sp }));
    }

    let mut last_role: Option<String> = None;

    // Map of original tool call ids to normalized ids (match TS `transformMessages`
    // toolCallIdMap): assistant tool calls are normalized, then tool results are
    // rewritten to the normalized id so they stay linked.
    let mut tool_call_id_map: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    let mut i = 0usize;
    while i < context.messages.len() {
        let msg = &context.messages[i];
        match msg {
            Message::User { content, .. } => {
                if compat.requires_assistant_after_tool_result
                    && last_role.as_deref() == Some("toolResult")
                {
                    params.push(json!({
                        "role": "assistant",
                        "content": "I have processed the tool results.",
                    }));
                }
                let text: String = content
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
                if images.is_empty() {
                    if !text.trim().is_empty() {
                        params.push(json!({ "role": "user", "content": text }));
                    }
                } else {
                    let mut parts: Vec<Value> = Vec::new();
                    if !text.trim().is_empty() {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    for b in images {
                        if let ContentBlock::Image { data, mime_type } = b {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": format!("data:{mime_type};base64,{data}") },
                            }));
                        }
                    }
                    if !parts.is_empty() {
                        params.push(json!({ "role": "user", "content": parts }));
                    }
                }
                last_role = Some("user".to_string());
            }
            Message::Assistant {
                content,
                api,
                provider,
                model: msg_model,
                ..
            } => {
                // TS `transformMessages` only normalizes tool call ids when the
                // assistant message came from a different model (isSameModel gate).
                let is_same_model =
                    provider == &model.provider && api == &model.api && msg_model == &model.id;
                let text_parts: Vec<Value> = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                            Some(json!({ "type": "text", "text": text }))
                        }
                        _ => None,
                    })
                    .collect();
                let assistant_text: String = text_parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect();
                let thinking_blocks: Vec<&ContentBlock> = content
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::Thinking { thinking, .. } if !thinking.trim().is_empty()))
                    .collect();
                // Replay metadata (TS `signedReasoningDetails ?? legacyReasoningDetails`):
                // a thinking block signature holding the serialized `reasoning_details`
                // array wins; older builds stored one encrypted detail on the tool
                // call's `thought_signature`. Computed before the content branches
                // because it applies whether or not thinking text is present.
                let signed_details = thinking_blocks.iter().find_map(|b| match b {
                    ContentBlock::Thinking {
                        thinking_signature, ..
                    } => parse_openai_reasoning_details(thinking_signature.as_deref()),
                    _ => None,
                });
                let legacy_details: Vec<Value> = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall {
                            thought_signature, ..
                        } => parse_legacy_encrypted_reasoning_detail(thought_signature.as_deref()),
                        _ => None,
                    })
                    .collect();
                let preserved_reasoning_details: Option<Vec<Value>> =
                    signed_details.or_else(|| {
                        if legacy_details.is_empty() {
                            None
                        } else {
                            Some(legacy_details)
                        }
                    });

                let mut msg_obj = serde_json::Map::new();
                msg_obj.insert("role".into(), json!("assistant"));
                msg_obj.insert(
                    "content".into(),
                    if compat.requires_assistant_after_tool_result {
                        json!("")
                    } else {
                        Value::Null
                    },
                );

                if !thinking_blocks.is_empty() {
                    if compat.requires_thinking_as_text {
                        let thinking_text: String = thinking_blocks
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let mut parts = vec![json!({ "type": "text", "text": thinking_text })];
                        parts.extend(text_parts);
                        msg_obj.insert("content".into(), json!(parts));
                    } else {
                        // Always send assistant content as a plain string
                        // (OpenAI Chat Completions standard format).
                        if !assistant_text.is_empty() {
                            msg_obj.insert("content".into(), json!(assistant_text));
                        }
                        if preserved_reasoning_details.is_none() {
                            // Use the signature from the first thinking block if
                            // available (llama.cpp server + gpt-oss).
                            let mut signature = match thinking_blocks[0] {
                                ContentBlock::Thinking {
                                    thinking_signature, ..
                                } => thinking_signature.clone(),
                                _ => None,
                            };
                            if model.provider == "opencode-go"
                                && signature.as_deref() == Some("reasoning")
                            {
                                signature = Some("reasoning_content".to_string());
                            }
                            if let Some(sig) = signature {
                                // v0.87.1 only injects a signature when it is
                                // one of the three known reasoning fields;
                                // arbitrary thinking signatures must not become
                                // assistant-message keys.
                                let is_reasoning_field = matches!(
                                    sig.as_str(),
                                    "reasoning" | "reasoning_content" | "reasoning_text"
                                );
                                if !sig.is_empty() && is_reasoning_field {
                                    let joined: String = thinking_blocks
                                        .iter()
                                        .filter_map(|b| match b {
                                            ContentBlock::Thinking { thinking, .. } => {
                                                Some(thinking.as_str())
                                            }
                                            _ => None,
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    msg_obj.insert(sig, json!(joined));
                                }
                            }
                        }
                    }
                } else if !assistant_text.is_empty() {
                    msg_obj.insert("content".into(), json!(assistant_text));
                }

                // TS convertMessages 对 custom 工具调用直接调 getGrammarToolInput，
                // 参数缺失时抛错并向上传播（流化为 stream error，走事件流），
                // 而不是静默降级为空字符串。
                let mut tool_calls: Vec<Value> = Vec::new();
                for block in content {
                    let ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } = block
                    else {
                        continue;
                    };
                    let custom_property = grammar_properties.get(name);
                    let normalized_id = if is_same_model {
                        id.clone()
                    } else {
                        normalize_tool_call_id(id, model)
                    };
                    if normalized_id != *id {
                        tool_call_id_map.insert(id.clone(), normalized_id.clone());
                    }
                    if let Some(property) = custom_property {
                        let input = super::openai_responses::get_grammar_tool_input(
                            name, arguments, property,
                        )?;
                        tool_calls.push(json!({
                            "id": normalized_id,
                            "type": "custom",
                            "custom": { "name": name, "input": input },
                        }));
                    } else {
                        tool_calls.push(json!({
                            "id": normalized_id,
                            "type": "function",
                            "function": { "name": name, "arguments": arguments.to_string() },
                        }));
                    }
                }
                if !tool_calls.is_empty() {
                    msg_obj.insert("tool_calls".into(), json!(tool_calls));
                }
                // Replay metadata last (TS sets it after content/tool_calls).
                if let Some(details) = preserved_reasoning_details.clone() {
                    msg_obj.insert("reasoning_details".into(), json!(details));
                }

                if compat.requires_reasoning_content_on_assistant_messages
                    && model.reasoning
                    && !msg_obj.contains_key("reasoning_content")
                {
                    msg_obj.insert("reasoning_content".into(), json!(""));
                }

                let has_content = match msg_obj.get("content") {
                    Some(Value::Null) => false,
                    Some(Value::String(s)) => !s.is_empty(),
                    Some(Value::Array(a)) => !a.is_empty(),
                    _ => false,
                };
                if !has_content && !msg_obj.contains_key("tool_calls") {
                    last_role = Some("assistant".to_string());
                    i += 1;
                    continue;
                }
                params.push(Value::Object(msg_obj));
                last_role = Some("assistant".to_string());
            }
            Message::ToolResult { .. } => {
                // Group consecutive tool results: extract text/images, emit one
                // `tool` message per result, then a single user image message
                // (match TS convertMessages).
                let mut image_blocks: Vec<Value> = Vec::new();
                let mut j = i;
                while j < context.messages.len() {
                    if !matches!(context.messages[j], Message::ToolResult { .. }) {
                        break;
                    }
                    let Message::ToolResult {
                        tool_call_id,
                        tool_name,
                        content,
                        ..
                    } = &context.messages[j]
                    else {
                        break;
                    };
                    let text_result: String = content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text, .. } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_images = content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::Image { .. }));
                    let has_text = !text_result.is_empty();
                    let tool_result_text = if has_text {
                        text_result
                    } else if has_images {
                        "(see attached image)".to_string()
                    } else {
                        "(no tool output)".to_string()
                    };
                    let mut tool_msg = serde_json::Map::new();
                    tool_msg.insert("role".into(), json!("tool"));
                    tool_msg.insert("content".into(), json!(tool_result_text));
                    let effective_id = tool_call_id_map
                        .get(tool_call_id)
                        .cloned()
                        .unwrap_or_else(|| tool_call_id.clone());
                    tool_msg.insert("tool_call_id".into(), json!(effective_id));
                    if compat.requires_tool_result_name {
                        tool_msg.insert("name".into(), json!(tool_name));
                    }
                    params.push(Value::Object(tool_msg));

                    if model.input.iter().any(|t| t == "image") {
                        for b in content {
                            if let ContentBlock::Image { data, mime_type } = b {
                                image_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("data:{mime_type};base64,{data}") },
                                }));
                            }
                        }
                    }
                    j += 1;
                }
                i = j - 1;

                if !image_blocks.is_empty() {
                    if compat.requires_assistant_after_tool_result {
                        params.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results.",
                        }));
                    }
                    let mut parts = vec![json!({
                        "type": "text",
                        "text": "Attached image(s) from tool result:",
                    })];
                    parts.extend(image_blocks);
                    params.push(json!({ "role": "user", "content": parts }));
                    last_role = Some("user".to_string());
                } else {
                    last_role = Some("toolResult".to_string());
                }
            }
            // A later system message may declare tool changes. The leading
            // message's tools are the request-level list, so only later
            // declarations become a Kimi-style `{role:"system", tools}` message
            // (TS `convertCompletionsMessages`: `i > 0 && anchorsAdditions`).
            Message::System {
                content,
                tools_added,
                ..
            } => {
                if i > 0 && anchors_additions {
                    let added_tools: Vec<Tool> = tools_added.clone().unwrap_or_default();
                    if !added_tools.is_empty() {
                        let mut kimi = serde_json::Map::new();
                        kimi.insert("role".into(), json!("system"));
                        kimi.insert("tools".into(), json!(convert_tools(&added_tools, compat)?));
                        params.push(Value::Object(kimi));
                    }
                }
                let _ = content;
            }
        }
        i += 1;
    }

    Ok(params)
}

/// Convert pi-ai tools to `OpenAI` tool definitions (match TS `convertTools`).
///
/// 与 TS 一致：constrained-sampling 解析失败（grammar 无可用变体 /
/// json_schema 必须 strict 但不受支持）时抛错传播（流化为 stream error，
/// 走事件流），而不是静默跳过或 eprintln。
fn convert_tools(
    tools: &[Tool],
    compat: &ResolvedOpenAICompletionsCompat,
) -> Result<Vec<Value>, String> {
    let mut result = Vec::new();
    for tool in tools {
        if let Some(grammar) = super::openai_responses::resolve_grammar_constrained_sampling(
            tool,
            compat.supports_openai_grammar_tools,
        )? {
            result.push(json!({
                "type": "custom",
                "custom": {
                    "name": tool.name,
                    "description": tool.description,
                    "format": {
                        "type": "grammar",
                        "grammar": {
                            "syntax": grammar.format,
                            "definition": grammar.definition,
                        },
                    },
                },
            }));
            continue;
        }
        let strict = super::openai_responses::resolve_json_schema_strict_sampling(
            tool,
            compat.supports_strict_mode,
        )?;
        // TS `convertTools` sends the strict-subset schema when strict is
        // active: closed objects, every property required, optional
        // non-nullable properties widened to `anyOf: [schema, null]`.
        // Sending the original schema with `strict: true` is rejected by
        // OpenAI with "Invalid schema ... strict mode".
        let parameters =
            crate::utils::strict_schema::get_json_schema_tool_parameters(&tool.parameters, strict)?;
        let mut function = serde_json::Map::new();
        function.insert("name".into(), json!(tool.name));
        function.insert("description".into(), json!(tool.description));
        function.insert("parameters".into(), parameters);
        if compat.supports_strict_mode {
            function.insert("strict".into(), json!(strict.unwrap_or(false)));
        }
        result.push(json!({
            "type": "function",
            "function": function,
        }));
    }
    Ok(result)
}

/// Map `OpenAI` finish reason to pi-ai `StopReason`.
fn map_stop_reason(reason: &str) -> (StopReason, Option<String>) {
    match reason {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "function_call" | "tool_calls" => (StopReason::ToolUse, None),
        "content_filter" => (
            StopReason::Error,
            Some("Provider finish_reason: content_filter".to_string()),
        ),
        "network_error" => (
            StopReason::Error,
            Some("Provider finish_reason: network_error".to_string()),
        ),
        other => (
            StopReason::Error,
            Some(format!("Provider finish_reason: {other}")),
        ),
    }
}

// ============================================================================
// OpenAI SSE parsing (different format from Anthropic)
// ============================================================================

/// Parse a single line from the `OpenAI` SSE stream.
/// `OpenAI` SSE format is simpler: each line is `data: <json>`, ending with `data: [DONE]`.
#[cfg(test)]
fn parse_openai_sse_chunk(line: &str) -> Option<Value> {
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    // Extract data field. Prefer the `data: ` form (standard SSE) so the
    // remainder carries no leading space; fall back to `data:` for senders
    // that omit the space. Behaviour is identical to the previous if/else
    // chain, expressed with `?` to satisfy clippy::question_mark.
    let data = line
        .strip_prefix("data: ")
        .or_else(|| line.strip_prefix("data:"))?;

    if data == "[DONE]" {
        return None; // end of stream marker
    }

    serde_json::from_str(data).ok()
}

/// Parse a streamed SSE event (already `data:`-decoded) into a chunk value.
fn parse_openai_sse_event(event: &crate::utils::sse::ServerSentEvent) -> Option<Value> {
    if event.data.is_empty() || event.data == "[DONE]" {
        return None;
    }
    serde_json::from_str(&event.data).ok()
}

/// Parse token usage from an `OpenAI` chunk.
///
/// Mirrors `parseChunkUsage` in `packages/ai/src/api/openai-completions.ts`:
/// - `input` excludes cache-read and cache-write tokens (clamped at 0);
/// - cache-read falls back to `prompt_cache_hit_tokens` for OpenRouter-style
///   providers that do not emit `prompt_tokens_details.cached_tokens`;
/// - cache-write comes from `prompt_tokens_details.cache_write_tokens`;
/// - `reasoning` comes from `completion_tokens_details.reasoning_tokens`
///   (OpenAI `completion_tokens` already includes reasoning tokens).
fn parse_chunk_usage(usage: &Value) -> Usage {
    let prompt_tokens = usage
        .get("prompt_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("prompt_tokens_details")
        .and_then(|v| v.get("cached_tokens"))
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(serde_json::Value::as_u64)
        })
        .unwrap_or(0);
    let cache_write = usage
        .get("prompt_tokens_details")
        .and_then(|v| v.get("cache_write_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let input = prompt_tokens.saturating_sub(cache_read + cache_write);
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|v| v.get("reasoning_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: Some(reasoning),
        total_tokens: input + output + cache_read + cache_write,
        cost: crate::types::UsageCost::default(),
    }
}

// ============================================================================
// StreamOpenAI: main streaming function
// ============================================================================

/// Stream a completion from the `OpenAI` Chat Completions API.
#[must_use]
pub fn stream_openai(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> AssistantMessageEventStream {
    let model = model.clone();
    let context = if get_compat(&model).supports_mid_convo_system_messages {
        context.clone()
    } else {
        context.collapsed()
    };
    stream_openai_common(model, context, options.cloned())
}
/// Owned-context variant used by the agent loop (avoids cloning the whole
/// transcript at the provider boundary).
#[must_use]
pub fn stream_openai_owned(
    model: Model,
    context: Context,
    options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    let context = if get_compat(&model).supports_mid_convo_system_messages {
        context
    } else {
        context.into_collapsed()
    };
    stream_openai_common(model, context, options)
}
fn stream_openai_common(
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
        let result = stream_openai_inner(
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

/// Whether the conversation contains tool calls/results (match TS `hasToolHistory`).
fn has_tool_history(messages: &[Message]) -> bool {
    for msg in messages {
        if matches!(msg, Message::ToolResult { .. }) {
            return true;
        }
        if let Message::Assistant { content, .. } = msg {
            if content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolCall { .. }))
            {
                return true;
            }
        }
    }
    false
}

fn clamp_openai_prompt_cache_key(key: Option<&str>) -> Option<String> {
    let key = key?;
    let chars: Vec<char> = key.chars().collect();
    if chars.len() > 64 {
        Some(chars[..64].iter().collect())
    } else {
        Some(key.to_string())
    }
}

/// Anthropic-style cache control for openrouter anthropic models
/// (match TS `getCompatCacheControl`).
fn get_compat_cache_control(
    compat: &ResolvedOpenAICompletionsCompat,
    cache_retention: &CacheRetention,
) -> Option<serde_json::Value> {
    if compat.cache_control_format.as_deref() != Some("anthropic")
        || *cache_retention == CacheRetention::None
    {
        return None;
    }
    let ttl = if *cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        Some("1h")
    } else {
        None
    };
    Some(match ttl {
        Some(t) => json!({ "type": "ephemeral", "ttl": t }),
        None => json!({ "type": "ephemeral" }),
    })
}

fn add_cache_control_to_message(message: &mut Value, cache_control: &Value) -> bool {
    if let Some(content) = message.get_mut("content") {
        match content {
            Value::String(s) => {
                if s.is_empty() {
                    return false;
                }
                *content = json!([{ "type": "text", "text": s, "cache_control": cache_control }]);
                return true;
            }
            Value::Array(parts) => {
                for part in parts.iter_mut().rev() {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(obj) = part.as_object_mut() {
                            obj.insert("cache_control".into(), cache_control.clone());
                        }
                        return true;
                    }
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

/// Apply Anthropic-style `cache_control` to the system prompt, the last tool
/// definition, and the last conversation message (match TS `applyAnthropicCacheControl`).
fn apply_anthropic_cache_control(
    messages: &mut [Value],
    tools: &mut Option<Vec<Value>>,
    cache_control: &Value,
) {
    // System/developer prompt (first match wins).
    for message in messages.iter_mut() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" || role == "developer" {
            add_cache_control_to_message(message, cache_control);
            break;
        }
    }
    // Last tool definition.
    if let Some(tools) = tools.as_mut() {
        if let Some(last) = tools.last_mut() {
            if let Some(obj) = last.as_object_mut() {
                obj.insert("cache_control".into(), cache_control.clone());
            }
        }
    }
    // Last user/assistant/tool message.
    for message in messages.iter_mut().rev() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if (role == "user" || role == "assistant" || role == "tool")
            && add_cache_control_to_message(message, cache_control)
        {
            break;
        }
    }
}

/// Resolve a chat-template kwarg value, supporting `$var`/`omitWhenOff`
/// placeholders (match TS `resolveChatTemplateKwargValue`).
fn resolve_chat_template_kwarg_value(
    model: &Model,
    options: Option<&StreamOptions>,
    value: &Value,
) -> Option<Value> {
    let reasoning_effort = options.and_then(|o| o.reasoning_effort.clone());
    match value {
        Value::Object(obj) => {
            if reasoning_effort.is_none()
                && obj
                    .get("omitWhenOff")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return None;
            }
            if obj.get("$var").and_then(Value::as_str) == Some("thinking.enabled") {
                return Some(Value::Bool(reasoning_effort.is_some()));
            }
            let mapped = match &reasoning_effort {
                Some(level) => model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|m| m.get(level).and_then(Option::as_deref))
                    .map(str::to_string),
                None => model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|m| m.get("off").and_then(Option::as_deref))
                    .map(str::to_string),
            };
            match mapped {
                Some(v) => Some(Value::String(v)),
                None => reasoning_effort.map(Value::String),
            }
        }
        _ => Some(value.clone()),
    }
}

/// Build `chat_template_kwargs` from compat values (match TS `buildChatTemplateValues`).
fn build_chat_template_values(
    model: &Model,
    options: Option<&StreamOptions>,
    values: &serde_json::Map<String, Value>,
) -> Option<serde_json::Map<String, Value>> {
    let mut resolved = serde_json::Map::new();
    for (key, value) in values {
        if let Some(r) = resolve_chat_template_kwarg_value(model, options, value) {
            resolved.insert(key.clone(), r);
        }
    }
    if resolved.is_empty() {
        None
    } else {
        Some(resolved)
    }
}

/// Map a reasoning level through the model's `thinkingLevelMap`
/// (match TS `model.thinkingLevelMap?.[level] ?? level` semantics).
fn resolve_effort(model: &Model, level: &str) -> Option<String> {
    match model.thinking_level_map.as_ref().and_then(|m| m.get(level)) {
        Some(Some(v)) => Some(v.clone()),
        // Explicitly disabled (null) → no effort field.
        Some(None) => None,
        None => Some(level.to_string()),
    }
}

/// Apply provider-specific thinking/reasoning request params
/// (match TS `buildParams` thinkingFormat branches).
fn apply_thinking_params(
    model: &Model,
    options: Option<&StreamOptions>,
    compat: &ResolvedOpenAICompletionsCompat,
    body: &mut serde_json::Map<String, Value>,
) {
    let reasoning_effort = options.and_then(|o| o.reasoning_effort.clone());
    let supports_reasoning_effort = compat.supports_reasoning_effort;
    match compat.thinking_format.as_str() {
        "zai" if model.reasoning => {
            body.insert(
                "thinking".into(),
                if reasoning_effort.is_some() {
                    json!({ "type": "enabled", "clear_thinking": false })
                } else {
                    json!({ "type": "disabled" })
                },
            );
            if let Some(level) = reasoning_effort.as_deref() {
                if supports_reasoning_effort {
                    if let Some(e) = resolve_effort(model, level) {
                        body.insert("reasoning_effort".into(), Value::String(e));
                    }
                }
            }
        }
        "qwen" if model.reasoning => {
            body.insert(
                "enable_thinking".into(),
                Value::Bool(reasoning_effort.is_some()),
            );
            if let Some(level) = reasoning_effort.as_deref() {
                if supports_reasoning_effort {
                    if let Some(e) = resolve_effort(model, level) {
                        body.insert("reasoning_effort".into(), Value::String(e));
                    }
                }
            }
        }
        "qwen-chat-template" if model.reasoning => {
            body.insert(
                "chat_template_kwargs".into(),
                json!({
                    "enable_thinking": reasoning_effort.is_some(),
                    "preserve_thinking": true,
                }),
            );
        }
        "chat-template" if model.reasoning => {
            if let Some(kwargs) =
                build_chat_template_values(model, options, &compat.chat_template_kwargs)
            {
                body.insert("chat_template_kwargs".into(), Value::Object(kwargs));
            }
        }
        "baseten" if model.reasoning => {
            if let Some(args) =
                build_chat_template_values(model, options, &compat.chat_template_args)
            {
                body.insert("chat_template_args".into(), Value::Object(args));
            }
            if supports_reasoning_effort {
                let requested = reasoning_effort.as_deref();
                let effort = match requested {
                    Some(level) => resolve_effort(model, level),
                    None => model
                        .thinking_level_map
                        .as_ref()
                        .and_then(|m| m.get("off").and_then(Option::as_deref))
                        .map(str::to_string),
                };
                if let Some(e) = effort {
                    body.insert("reasoning_effort".into(), Value::String(e));
                }
            }
        }
        "deepseek" if model.reasoning => {
            if reasoning_effort.is_some() {
                body.insert("thinking".into(), json!({ "type": "enabled" }));
            } else if model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get("off").and_then(Option::as_deref))
                .is_some()
            {
                body.insert("thinking".into(), json!({ "type": "disabled" }));
            }
            if let Some(level) = reasoning_effort.as_deref() {
                if supports_reasoning_effort {
                    let effort = resolve_effort(model, level).unwrap_or_else(|| level.to_string());
                    body.insert("reasoning_effort".into(), Value::String(effort));
                }
            }
        }
        "openrouter" if model.reasoning => {
            if reasoning_effort.is_some() {
                let effort = resolve_effort(model, reasoning_effort.as_deref().unwrap_or(""))
                    .unwrap_or_else(|| reasoning_effort.clone().unwrap_or_default());
                body.insert("reasoning".into(), json!({ "effort": effort }));
            } else if model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get("off").and_then(Option::as_deref))
                .is_some()
            {
                let off = model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|m| m.get("off").and_then(Option::as_deref))
                    .map(str::to_string)
                    .unwrap_or_else(|| "none".to_string());
                body.insert("reasoning".into(), json!({ "effort": off }));
            }
        }
        "ant-ling" if model.reasoning && reasoning_effort.is_some() => {
            if let Some(e) = resolve_effort(model, reasoning_effort.as_deref().unwrap_or("")) {
                body.insert("reasoning".into(), json!({ "effort": e }));
            }
        }
        "together" if model.reasoning => {
            body.insert(
                "reasoning".into(),
                json!({ "enabled": reasoning_effort.is_some() }),
            );
            if let Some(level) = reasoning_effort.as_deref() {
                if supports_reasoning_effort {
                    let effort = resolve_effort(model, level).unwrap_or_else(|| level.to_string());
                    body.insert("reasoning_effort".into(), Value::String(effort));
                }
            }
        }
        "string-thinking" if model.reasoning => {
            if reasoning_effort.is_some() {
                let level = reasoning_effort.as_deref().unwrap_or("");
                let effort = resolve_effort(model, level).unwrap_or_else(|| level.to_string());
                body.insert("thinking".into(), Value::String(effort));
            } else if model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get("off").and_then(Option::as_deref))
                .is_some()
            {
                let off = model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|m| m.get("off").and_then(Option::as_deref))
                    .map(str::to_string)
                    .unwrap_or_else(|| "none".to_string());
                body.insert("thinking".into(), Value::String(off));
            }
        }
        _ => {
            // OpenAI-style reasoning_effort.
            if let Some(level) = reasoning_effort.as_deref() {
                if model.reasoning && supports_reasoning_effort {
                    if let Some(e) = resolve_effort(model, level) {
                        body.insert("reasoning_effort".into(), Value::String(e));
                    }
                }
            } else if model.reasoning && supports_reasoning_effort {
                if let Some(off) = model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|m| m.get("off").and_then(Option::as_deref))
                {
                    body.insert("reasoning_effort".into(), Value::String(off.to_string()));
                }
            }
        }
    }

    if let Some(priority) = compat.vllm_priority {
        body.insert("priority".into(), Value::Number(priority.into()));
    }

    // vLLM caps reasoning with a top-level thinking_token_budget
    // (match TS buildParams).
    if compat.supports_thinking_token_budget && reasoning_effort.is_some() && model.reasoning {
        let level = if reasoning_effort.as_deref() == Some("xhigh")
            || reasoning_effort.as_deref() == Some("max")
        {
            "high"
        } else {
            reasoning_effort.as_deref().unwrap_or("")
        };
        let budget_value = |default: u64| -> Option<u64> {
            options
                .and_then(|o| o.thinking_budgets.as_ref())
                .and_then(|b| match level {
                    "minimal" => b.minimal,
                    "low" => b.low,
                    "medium" => b.medium,
                    "high" => b.high,
                    _ => None,
                })
                .or(Some(default))
        };
        let budget_floor = match level {
            "minimal" => budget_value(1024),
            "low" => budget_value(2048),
            "medium" => budget_value(8192),
            "high" => budget_value(16384),
            _ => None,
        };
        let ceiling = body
            .get("max_tokens")
            .and_then(Value::as_u64)
            .or_else(|| body.get("max_completion_tokens").and_then(Value::as_u64))
            .or(Some(model.max_tokens));
        if let (Some(floor), Some(ceiling)) = (budget_floor, ceiling) {
            let budget = floor.min(ceiling.saturating_sub(1024));
            if budget > 0 {
                let budget_field = compat
                    .thinking_token_budget_field
                    .as_deref()
                    .unwrap_or("thinking_token_budget");
                body.insert(budget_field.into(), Value::Number(budget.into()));
            }
        }
    }
}

async fn stream_openai_inner(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
    api_key: Option<&str>,
    tx: &tokio::sync::mpsc::UnboundedSender<AssistantMessageEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // api_key 为 None / 空字符串时，不发 Authorization header。
    // 本地 provider（如 Ollama）不需要鉴权；需要鉴权的 provider 没带 key
    // 时，缺少 header 会被服务端以 401 拒绝，行为与发空 Bearer 一致。
    let api_key = api_key.filter(|k| !k.is_empty());
    let max_tokens = options.and_then(|o| o.max_tokens);
    let temperature = options.and_then(|o| o.temperature);
    let signal = options.and_then(|o| o.signal.clone());
    // Idle timeout (TS `httpIdleTimeoutMs` → undici `bodyTimeout`): fire only
    // when no SSE data arrives for this long, so long-but-active streams are
    // never cut off. 0 / i32::MAX disable it.
    let idle_timeout = crate::utils::idle::resolve_idle_timeout(options.and_then(|o| o.timeout_ms));

    // Per-request HTTP client injection (TS per-request `fetch`): hosts can
    // supply a custom client (proxy/TLS/timeouts/mocks).
    let http_client = options
        .and_then(|o| o.http_client.clone())
        .unwrap_or_else(|| std::sync::Arc::new(HttpClient::new()));
    let compat = get_compat(model);
    // Later system messages may anchor tool additions (TS
    // `resolveTranscriptTools(context.messages, supportsMidConvoSystemMessages &&
    // supportsMidConvoToolAdditions)`).
    let anchors_additions =
        compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions;

    let grammar_properties = super::openai_responses::grammar_tool_input_properties(
        context,
        compat.supports_openai_grammar_tools,
    );
    // 对齐 TS convertMessages：先 transformMessages（图片降级/thinking
    // 预处理/tool call id 归一化/孤儿合成/跳过 errored-aborted）。
    let transformed = crate::utils::transform::transform_messages(
        &context.messages,
        model,
        &|id: &str, m: &Model, _p: &str, _a: &str| normalize_tool_call_id(id, m),
    );
    let transformed_context = Context {
        system_prompt: context.system_prompt.clone(),
        messages: transformed,
        tools: context.tools.clone(),
    };
    let mut messages = convert_messages(
        model,
        &transformed_context,
        &compat,
        &grammar_properties,
        anchors_additions,
    )?;

    // Cache retention (match TS `resolveCacheRetention`).
    let cache_retention = options
        .and_then(|o| o.cache_retention.clone())
        .unwrap_or_else(|| {
            if crate::env_api_keys::get_provider_env_value(
                "PI_CACHE_RETENTION",
                options.and_then(|o| o.env.as_ref()),
            )
            .as_deref()
                == Some("long")
            {
                CacheRetention::Long
            } else {
                CacheRetention::Short
            }
        });
    let prompt_cache_key = if (model.base_url.contains("api.openai.com")
        && cache_retention != CacheRetention::None)
        || (cache_retention == CacheRetention::Long && compat.supports_long_cache_retention)
    {
        clamp_openai_prompt_cache_key(options.and_then(|o| o.session_id.as_deref()))
    } else {
        None
    };
    let prompt_cache_retention =
        if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
            Some("24h")
        } else {
            None
        };

    // Tools come from the transcript (TS `resolveTranscriptTools`): the initial
    // `toolsAdded` when additions anchor the list, else the current set. Some
    // providers require a tools param when the conversation has tool history.
    let anchors_additions =
        compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions;
    let (request_tools, _) = crate::utils::transcript::resolve_transcript_tools_for(
        &context.messages,
        anchors_additions,
        context.tools.as_deref(),
    );
    let mut tools = if request_tools.is_empty() {
        if has_tool_history(&context.messages) {
            Some(Vec::new())
        } else {
            None
        }
    } else {
        Some(convert_tools(&request_tools, &compat)?)
    };

    // Anthropic-style cache control on messages/tools.
    if let Some(cache_control) = get_compat_cache_control(&compat, &cache_retention) {
        apply_anthropic_cache_control(&mut messages, &mut tools, &cache_control);
    }

    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), Value::String(model.id.clone()));
    body.insert("messages".to_string(), serde_json::to_value(&messages)?);
    body.insert("stream".to_string(), Value::Bool(true));
    if let Some(key) = prompt_cache_key {
        body.insert("prompt_cache_key".to_string(), Value::String(key));
    }
    if let Some(ret) = prompt_cache_retention {
        body.insert(
            "prompt_cache_retention".to_string(),
            Value::String(ret.to_string()),
        );
    }
    if compat.supports_usage_in_streaming {
        body.insert(
            "stream_options".to_string(),
            serde_json::json!({"include_usage": true}),
        );
    }
    if compat.supports_store {
        body.insert("store".to_string(), Value::Bool(false));
    }

    if let Some(mt) = max_tokens {
        body.insert(compat.max_tokens_field.clone(), Value::Number(mt.into()));
    }
    if let Some(t) = temperature {
        body.insert(
            "temperature".to_string(),
            Value::Number(
                serde_json::Number::from_f64(t).unwrap_or_else(|| serde_json::Number::from(1)),
            ),
        );
    }
    if let Some(ref t) = tools {
        body.insert("tools".to_string(), serde_json::to_value(t)?);
        if compat.zai_tool_stream {
            body.insert("tool_stream".to_string(), Value::Bool(true));
        }
    }
    // TS #8607: a `tool_choice` without tools can be rejected by gateways
    // (e.g. during compaction) — only send it when tools are present.
    let has_tools = tools.as_ref().is_some_and(|t| !t.is_empty());
    if has_tools {
        if let Some(ref tc) = options.and_then(|o| o.tool_choice.as_ref()) {
            body.insert("tool_choice".to_string(), serde_json::to_value(tc)?);
        }
    }

    apply_thinking_params(model, options, &compat, &mut body);

    if let Some(priority) = compat.vllm_priority {
        body.insert("priority".into(), Value::Number(priority.into()));
    }

    // vLLM caps reasoning with a top-level thinking_token_budget. Independent
    // of thinkingFormat: reasoning and the answer share max_tokens here, so
    // an uncapped reasoning phase can consume the whole response and leave no
    // answer and no tool call (TS `buildParams`).
    if compat.supports_thinking_token_budget
        && options
            .and_then(|o| o.reasoning_effort.as_deref())
            .is_some()
        && model.reasoning
    {
        let level = options
            .and_then(|o| o.reasoning_effort.as_deref())
            .map(|e| if e == "xhigh" { "high" } else { e })
            .unwrap_or("high");
        let budgets = crate::types::ThinkingBudgets {
            minimal: options
                .and_then(|o| o.thinking_budgets.as_ref())
                .and_then(|b| b.minimal)
                .or(Some(1024)),
            low: options
                .and_then(|o| o.thinking_budgets.as_ref())
                .and_then(|b| b.low)
                .or(Some(2048)),
            medium: options
                .and_then(|o| o.thinking_budgets.as_ref())
                .and_then(|b| b.medium)
                .or(Some(8192)),
            high: options
                .and_then(|o| o.thinking_budgets.as_ref())
                .and_then(|b| b.high)
                .or(Some(16_384)),
        };
        let budget_level = match level {
            "minimal" => budgets.minimal.unwrap_or(1024),
            "low" => budgets.low.unwrap_or(2048),
            "medium" => budgets.medium.unwrap_or(8192),
            _ => budgets.high.unwrap_or(16_384),
        };
        let ceiling = body
            .get(compat.max_tokens_field.as_str())
            .and_then(Value::as_u64)
            .or_else(|| {
                body.get(if compat.max_tokens_field == "max_tokens" {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                })
                .and_then(Value::as_u64)
            })
            .unwrap_or(model.max_tokens);
        // Always leave room for the answer (TS MIN_ANSWER_TOKENS = 1024).
        let budget = budget_level.min(ceiling.saturating_sub(1024));
        if budget > 0 {
            let budget_field = compat
                .thinking_token_budget_field
                .as_deref()
                .unwrap_or("thinking_token_budget");
            body.insert(budget_field.into(), Value::Number(budget.into()));
        }
    }

    // Last so custom keys override the named request fields (TS
    // `Object.assign(params, options.samplingParams)`).
    if let Some(sp) = options.and_then(|o| o.sampling_params.as_ref()) {
        for (k, v) in sp {
            body.insert(k.clone(), v.clone());
        }
    }

    // OpenRouter provider routing preferences.
    if let Some(routing) = &compat.open_router_routing {
        body.insert("provider".to_string(), serde_json::to_value(routing)?);
    }

    // Check abort signal
    if let Some(ref rx) = signal {
        if *rx.borrow() {
            return Err("Request was aborted".into());
        }
    }

    let request_body = Value::Object(body);
    // Allow extensions to modify the request payload (match TS `onPayload`).
    let request_body = if let Some(on_payload) = options.and_then(|o| o.on_payload.as_ref()) {
        match on_payload(request_body).await {
            Some(modified) => modified,
            None => return Err("Request cancelled by extension".into()),
        }
    } else {
        request_body
    };
    // [vision-debug]
    if std::env::var("PI_DEBUG_BODY").is_ok() {
        let _ = std::fs::write(
            "/tmp/pi_openai_body.json",
            serde_json::to_string_pretty(&request_body).unwrap_or_default(),
        );
    }
    let mut headers: Vec<(String, String)> =
        vec![("Content-Type".to_string(), "application/json".to_string())];
    // Static catalog headers (match TS `createClient`: `{...model.headers}`).
    if let Some(model_headers) = &model.headers {
        for (key, value) in model_headers {
            headers.push((key.clone(), value.clone()));
        }
    }
    if let Some(key) = api_key {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
    }
    // Session-affinity headers (match TS createClient).
    if let Some(session_id) = options.and_then(|o| o.session_id.clone()) {
        if compat.send_session_affinity_headers {
            if compat.session_affinity_format == "openrouter" {
                headers.push(("x-session-id".to_string(), session_id));
            } else {
                if compat.session_affinity_format == "openai" {
                    headers.push(("session_id".to_string(), session_id.clone()));
                }
                headers.push(("x-client-request-id".to_string(), session_id.clone()));
                headers.push(("x-session-affinity".to_string(), session_id));
            }
        }
    }
    // Request-scoped headers override the above (match TS `optionsHeaders`,
    // merged last) — carries provider-attribution headers such as
    // `x-opencode-session`.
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
    let mut request = http_client
        .post(format!(
            "{}/chat/completions",
            model.base_url.trim_end_matches('/')
        ))
        .json(&request_body);
    for (k, v) in &headers {
        request = request.header(k, v);
    }

    // Send the request with HTTP-level retry (match TS `retryProviderRequest`):
    // transient errors (network, 408/409/429, 5xx) are retried with exponential
    // backoff honoring retry-after headers; the abort signal interrupts sleeps.
    let request = request.build()?;
    let response = crate::utils::provider_retry::send_with_retry(
        request,
        &http_client,
        signal.clone(),
        options.and_then(|o| o.max_retries),
        options.and_then(|o| o.max_retry_delay_ms),
        idle_timeout,
        "OpenAI API error",
    )
    .await
    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;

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

    // Stream the SSE body incrementally (match TS openai-completions streaming).
    let events = crate::utils::sse::sse_events_stream(
        response.bytes_stream().map(|item| item.map(|b| b.to_vec())),
    );
    futures::pin_mut!(events);

    // Initialize output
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
    use futures::StreamExt;
    let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
    // `reasoning_details` are replay metadata, not user-visible deltas: keep
    // them in memory and serialize once into the thinking block's signature
    // (TS `streamedReasoningDetails` + `applyStreamedReasoningDetails`).
    let mut streamed_reasoning_details: Vec<Value> = Vec::new();
    let mut has_finish_reason = false;

    // Track current streaming blocks
    struct ToolCallBlock {
        content_index: usize,
        id: String,
        name: String,
        partial_args: String,
        custom_input: Option<super::openai_responses::CustomToolCallStream>,
    }

    let mut current_text: Option<(usize, String)> = None; // (content_index, text)
                                                          // Two lookup maps, both index into tool_call_blocks Vec
    let mut tool_call_blocks: Vec<ToolCallBlock> = Vec::new();
    let mut tool_call_blocks_by_index: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut tool_call_blocks_by_id: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    use futures::StreamExt;

    // Abort future completes when the signal flips true; with no signal it never
    // completes. Selecting on it interrupts the SSE read immediately on abort.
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
            res = crate::utils::idle::with_idle_timeout(events.next(), idle_timeout) => match res {
                Ok(event) => event,
                Err(()) => {
                    // Idle timeout: no response data for `timeout_ms`. Emit a
                    // retryable error (message matches `timed? out`) so the
                    // agent-level auto-retry resumes the turn, matching TS
                    // (undici bodyTimeout rejects the read → retry classifier).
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
                // Abort requested — mark the message as aborted (matching TS
                // `output.stopReason = signal.aborted ? "aborted" : "error"`)
                // so downstream compaction/retry checks skip it.
                output.stop_reason = StopReason::Aborted;
                output.error_message = Some("Request was aborted".to_string());
                let _ = tx.send(AssistantMessageEvent::Error {
                    reason: StopReason::Aborted,
                    error: output.snapshot(),
                });
                return Ok(());
            }
        };
        let Some(event) = next else {
            break;
        };
        let event = event?;
        let Some(chunk) = parse_openai_sse_event(&event) else {
            continue;
        };
        // (Abort is handled by the select above; no per-chunk poll needed.)

        // Capture response ID and model (routed model surfaces on responseModel
        // when it differs from the requested id — match TS openai-completions).
        if output.response_id.is_none() {
            if let Some(id) = chunk.get("id").and_then(|v| v.as_str()) {
                output.response_id = Some(id.to_string());
            }
        }
        if output.response_model.is_none() {
            if let Some(m) = chunk.get("model").and_then(|v| v.as_str()) {
                if !m.is_empty() && m != model.id {
                    output.response_model = Some(m.to_string());
                }
            }
        }

        // Parse usage if present
        if let Some(usage) = chunk.get("usage") {
            output.usage = parse_chunk_usage(usage);
        }

        // Parse choices
        let Some(choices) = chunk.get("choices").and_then(|v| v.as_array()) else {
            continue;
        };

        if choices.is_empty() {
            continue;
        }
        let choice = &choices[0];

        // Fallback: some providers (e.g. Moonshot) return usage in
        // choice.usage instead of the standard chunk.usage (matching TS).
        if chunk.get("usage").is_none() {
            if let Some(usage) = choice.get("usage") {
                output.usage = parse_chunk_usage(usage);
            }
        }

        // Check finish reason
        if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            if !reason.is_empty() {
                let (stop_reason, error_message) = map_stop_reason(reason);
                output.stop_reason = stop_reason;
                output.raw_stop_reason = Some(reason.to_string());
                if let Some(msg) = error_message {
                    output.error_message = Some(msg);
                }
                has_finish_reason = true;
            }
        }

        // Parse delta
        let Some(delta) = choice.get("delta") else {
            continue;
        };

        // Text content
        if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
            if !content.is_empty() {
                if current_text.is_none() {
                    let ci = output.content.len();
                    output.content.push(ContentBlock::text(""));
                    let _ = tx.send(AssistantMessageEvent::TextStart {
                        content_index: ci,
                        partial: output.arc(),
                    });
                    current_text = Some((ci, String::new()));
                }
                if let Some((ci, ref mut text)) = current_text {
                    text.push_str(content);
                    if let Some(ContentBlock::Text {
                        text: ref mut t, ..
                    }) = output.content.get_mut(ci)
                    {
                        t.clone_from(text);
                    }
                    let _ = tx.send(AssistantMessageEvent::TextDelta {
                        content_index: ci,
                        delta: content.to_string(),
                        partial: output.arc(),
                    });
                }
            }
        }

        // Reasoning content: use the FIRST non-empty of reasoning_content
        // (llama.cpp) / reasoning / reasoning_text (match TS openai-completions),
        // to avoid duplicates when endpoints return more than one.
        let reasoning_field = ["reasoning_content", "reasoning", "reasoning_text"]
            .iter()
            .find(|f| {
                delta
                    .get(**f)
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            })
            .copied();
        if let Some(field) = reasoning_field {
            let reasoning = delta
                .get(field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !reasoning.is_empty() {
                // opencode-go maps the `reasoning` field to a
                // `reasoning_content` signature (match TS).
                let thinking_signature = if model.provider == "opencode-go" && field == "reasoning"
                {
                    "reasoning_content"
                } else {
                    field
                };
                // For simplicity, treat reasoning as thinking blocks
                // Find or create a thinking block
                let thinking_idx = output
                    .content
                    .iter()
                    .position(|b| matches!(b, ContentBlock::Thinking { .. }));
                if let Some(ti) = thinking_idx {
                    if let Some(ContentBlock::Thinking {
                        thinking: ref mut t,
                        ..
                    }) = output.content.get_mut(ti)
                    {
                        t.push_str(&reasoning);
                        let _ = tx.send(AssistantMessageEvent::ThinkingDelta {
                            content_index: ti,
                            delta: reasoning.clone(),
                            partial: output.arc(),
                        });
                    }
                } else {
                    let ci = output.content.len();
                    // Match v0.87.1 `ensureThinkingBlock`: emit an empty
                    // thinking block with `thinking_start`, then append this
                    // first chunk through `thinking_delta` (not folded into
                    // the start event's partial).
                    output.content.push(ContentBlock::Thinking {
                        thinking: String::new(),
                        thinking_signature: Some(thinking_signature.to_string()),
                        redacted: None,
                    });
                    let _ = tx.send(AssistantMessageEvent::ThinkingStart {
                        content_index: ci,
                        partial: output.arc(),
                    });
                    if let Some(ContentBlock::Thinking {
                        thinking: ref mut t,
                        ..
                    }) = output.content.get_mut(ci)
                    {
                        t.push_str(&reasoning);
                    }
                    let _ = tx.send(AssistantMessageEvent::ThinkingDelta {
                        content_index: ci,
                        delta: reasoning.clone(),
                        partial: output.arc(),
                    });
                }
            }
        }

        // Structured reasoning deltas (OpenRouter / Gemini 类网关): merge them
        // into the replay buffer and make sure a thinking block exists so the
        // signature has somewhere to live (TS `ensureThinkingBlock("")`).
        if let Some(details) = delta.get("reasoning_details").and_then(|v| v.as_array()) {
            for detail in details {
                if !is_openai_reasoning_detail(detail) {
                    continue;
                }
                let thinking_idx = output
                    .content
                    .iter()
                    .position(|b| matches!(b, ContentBlock::Thinking { .. }));
                if thinking_idx.is_none() {
                    let ci = output.content.len();
                    output.content.push(ContentBlock::Thinking {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                    });
                    let _ = tx.send(AssistantMessageEvent::ThinkingStart {
                        content_index: ci,
                        partial: output.arc(),
                    });
                }
                append_openai_reasoning_detail(&mut streamed_reasoning_details, detail.clone());
            }
        }

        // Tool calls — using dual-map lookup (by index, by id) aligned with TS pi
        if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tool_calls {
                let stream_index = tc
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let tc_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let tc_function = tc.get("function");
                let tc_custom = tc.get("custom");
                // TS 0.83 (#7288): `function.name ?? custom.name` — a delta
                // with both a valid function payload and an empty custom
                // object must not discard the function arguments.
                let tc_name = tc_function
                    .and_then(|f| f.get("name").and_then(|v| v.as_str()))
                    .or_else(|| tc_custom.and_then(|c| c.get("name").and_then(|v| v.as_str())))
                    .unwrap_or("");
                // Custom input only applies when there is no function payload
                // (TS `toolCall.custom && !toolCall.function`).
                let custom_input_property = if tc_custom.is_some() && tc_function.is_none() {
                    Some(
                        grammar_properties
                            .get(tc_name)
                            .cloned()
                            .unwrap_or_else(|| "input".to_string()),
                    )
                } else {
                    None
                };

                // Find or create tool call block (TS: ensureToolCallBlock)
                let block_idx = tool_call_blocks_by_index
                    .get(&stream_index)
                    .copied()
                    .or_else(|| {
                        if tc_id.is_empty() {
                            None
                        } else {
                            tool_call_blocks_by_id.get(tc_id).copied()
                        }
                    });

                if let Some(bi) = block_idx {
                    let block = &mut tool_call_blocks[bi];
                    if !tc_id.is_empty() && block.id.is_empty() {
                        block.id = tc_id.to_string();
                        tool_call_blocks_by_id.insert(block.id.clone(), bi);
                    }
                    if !block.name.is_empty() {
                        // keep existing name
                    } else if !tc_name.is_empty() {
                        block.name = tc_name.to_string();
                    }
                    if let Some(func) = tc_function {
                        if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                            block.partial_args.push_str(args);
                            if let Ok(parsed) = serde_json::from_str::<Value>(&block.partial_args) {
                                if let Some(ContentBlock::ToolCall {
                                    arguments: ref mut a,
                                    ..
                                }) = output.content.get_mut(block.content_index)
                                {
                                    *a = parsed;
                                }
                            }
                            let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                                content_index: block.content_index,
                                delta: args.to_string(),
                                partial: output.arc(),
                            });
                        }
                    } else if let Some(custom_input) = block.custom_input.as_mut() {
                        // Custom tool call input delta (TS
                        // `toolCall.custom?.input` branch).
                        if let Some(input) =
                            tc_custom.and_then(|c| c.get("input").and_then(|v| v.as_str()))
                        {
                            let current_args = match &output.content[block.content_index] {
                                ContentBlock::ToolCall { arguments, .. } => arguments,
                                _ => &Value::Null,
                            };
                            let next_input = super::openai_responses::get_custom_tool_call_input(
                                current_args,
                                &custom_input.property,
                            ) + input;
                            let current_args = match &mut output.content[block.content_index] {
                                ContentBlock::ToolCall { arguments, .. } => arguments,
                                _ => &mut Value::Null,
                            };
                            let delta = super::openai_responses::append_custom_tool_call_input(
                                custom_input,
                                current_args,
                                next_input,
                                false,
                            )
                            .unwrap_or_default();
                            if let Some(d) = delta {
                                let _ = tx.send(AssistantMessageEvent::ToolCallDelta {
                                    content_index: block.content_index,
                                    delta: d,
                                    partial: output.arc(),
                                });
                            }
                        }
                    }
                } else {
                    let ci = output.content.len();
                    let name = tc_name.to_string();
                    let mut first_args = String::new();
                    if let Some(func) = tc_function {
                        if let Some(a) = func.get("arguments").and_then(|v| v.as_str()) {
                            first_args = a.to_string();
                        }
                    }
                    let mut args_val = serde_json::from_str::<Value>(&first_args)
                        .unwrap_or_else(|_| Value::Object(serde_json::Map::default()));
                    let custom_stream = match custom_input_property {
                        Some(property) => {
                            let mut m = serde_json::Map::new();
                            m.insert(property.clone(), Value::String(String::new()));
                            args_val = Value::Object(m);
                            Some(super::openai_responses::CustomToolCallStream {
                                property,
                                buffer:
                                    super::openai_responses::GrammarToolInputJsonBuffer::default(),
                            })
                        }
                        None => None,
                    };

                    output.content.push(ContentBlock::ToolCall {
                        id: tc_id.to_string(),
                        name: name.clone(),
                        arguments: args_val,
                        thought_signature: None,
                        namespace: None,
                    });
                    let _ = tx.send(AssistantMessageEvent::ToolCallStart {
                        content_index: ci,
                        partial: output.arc(),
                    });

                    let bi = tool_call_blocks.len();
                    tool_call_blocks.push(ToolCallBlock {
                        content_index: ci,
                        id: tc_id.to_string(),
                        name,
                        partial_args: first_args,
                        custom_input: custom_stream,
                    });
                    tool_call_blocks_by_index.insert(stream_index, bi);
                    if !tc_id.is_empty() {
                        tool_call_blocks_by_id.insert(tc_id.to_string(), bi);
                    }
                }
            }
        }
    }

    // If the stream ended with an abort requested, mark the message aborted
    // (TS `stopReason = signal.aborted ? "aborted" : "error"`) so downstream
    // compaction/retry skip it.
    if let Some(ref rx) = signal {
        if *rx.borrow() {
            output.stop_reason = StopReason::Aborted;
            output.error_message = Some("Request was aborted".to_string());
            apply_streamed_reasoning_details(&mut output, &streamed_reasoning_details);
            let _ = tx.send(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: output.snapshot(),
            });
            return Ok(());
        }
    }
    if !has_finish_reason {
        output.stop_reason = StopReason::Error;
        output.error_message = Some("Stream ended without finish_reason".to_string());
        apply_streamed_reasoning_details(&mut output, &streamed_reasoning_details);
        let _ = tx.send(AssistantMessageEvent::Error {
            reason: StopReason::Error,
            error: output.snapshot(),
        });
        return Ok(());
    }

    // Finalize all blocks
    if let Some((ci, text)) = current_text {
        let _ = tx.send(AssistantMessageEvent::TextEnd {
            content_index: ci,
            content: text,
            partial: output.arc(),
        });
    }
    // TS `finishBlock`: the thinking block closes with the replay signature
    // attached (thinking_end carries the block content).
    if let Some(ti) = output
        .content
        .iter()
        .position(|b| matches!(b, ContentBlock::Thinking { .. }))
    {
        apply_streamed_reasoning_details(&mut output, &streamed_reasoning_details);
        if let Some(ContentBlock::Thinking { thinking, .. }) = output.content.get(ti) {
            let thinking = thinking.clone();
            let _ = tx.send(AssistantMessageEvent::ThinkingEnd {
                content_index: ti,
                content: thinking,
                partial: output.arc(),
            });
        }
    }
    for block in &tool_call_blocks {
        if let Some(ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        }) = output.content.get(block.content_index)
        {
            let tool_call =
                crate::types::ToolCall::new(id.clone(), name.clone(), arguments.clone());
            let _ = tx.send(AssistantMessageEvent::ToolCallEnd {
                content_index: block.content_index,
                tool_call,
                partial: output.arc(),
            });
        }
    }

    // Calculate cost
    crate::models::calculate_cost(model, &mut output.usage);

    // v0.87.1 throws for `error`/`pending`; the catch emits an `error` event.
    if matches!(
        output.stop_reason,
        StopReason::Error | StopReason::Pending
    ) {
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

/// TS `applyStreamedReasoningDetails`: serialize the accumulated
/// `reasoning_details` into the thinking block's signature (once, at finalize
/// time) so a later replay can send them back instead of a raw reasoning field.
fn apply_streamed_reasoning_details(
    output: &mut crate::types::AssistantMessage,
    details: &[Value],
) {
    if details.is_empty() {
        return;
    }
    let serialized = match serde_json::to_string(&Value::Array(details.to_vec())) {
        Ok(s) => s,
        Err(_) => return,
    };
    if let Some(ContentBlock::Thinking {
        thinking_signature, ..
    }) = output
        .content
        .iter_mut()
        .find(|b| matches!(b, ContentBlock::Thinking { .. }))
    {
        *thinking_signature = Some(serialized);
    }
}

#[cfg(test)]
mod reasoning_details_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn detail_summary(text: &str) -> Value {
        serde_json::json!({ "type": "reasoning.summary", "summary": text, "id": "r1" })
    }

    /// Consecutive summary/text deltas merge into one logical entry; encrypted
    /// entries stay discrete (TS `appendOpenAIReasoningDetail`).
    #[test]
    fn append_merges_delta_entries() {
        let mut details = Vec::new();
        append_openai_reasoning_detail(&mut details, detail_summary("ab"));
        append_openai_reasoning_detail(&mut details, detail_summary("cd"));
        append_openai_reasoning_detail(
            &mut details,
            serde_json::json!({ "type": "reasoning.encrypted", "data": "opaque", "id": "r2" }),
        );
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["summary"], "abcd");
        assert_eq!(details[1]["type"], "reasoning.encrypted");
        // Text deltas merge too, and keep the first signature seen.
        let mut texts = Vec::new();
        append_openai_reasoning_detail(
            &mut texts,
            serde_json::json!({ "type": "reasoning.text", "text": "a", "signature": "sig" }),
        );
        append_openai_reasoning_detail(
            &mut texts,
            serde_json::json!({ "type": "reasoning.text", "text": "b" }),
        );
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0]["text"], "ab");
        assert_eq!(texts[0]["signature"], "sig");
    }

    /// Only well-formed details are accepted (bad type / missing payload /
    /// wrong field types are dropped).
    #[test]
    fn validation_rejects_malformed_details() {
        assert!(is_openai_reasoning_detail(&detail_summary("x")));
        assert!(!is_openai_reasoning_detail(
            &serde_json::json!({ "type": "reasoning.summary" })
        ));
        assert!(!is_openai_reasoning_detail(
            &serde_json::json!({ "type": "reasoning.text", "text": 1 })
        ));
        assert!(!is_openai_reasoning_detail(
            &serde_json::json!({ "type": "reasoning.encrypted", "data": "d", "index": "x" })
        ));
        assert!(!is_openai_reasoning_detail(
            &serde_json::json!({ "type": "unknown", "data": "d" })
        ));
    }

    #[test]
    fn parse_roundtrips_serialized_details() {
        let details = vec![detail_summary("hello")];
        let serialized = serde_json::to_string(&Value::Array(details.clone())).unwrap();
        assert_eq!(
            parse_openai_reasoning_details(Some(&serialized)),
            Some(details)
        );
        // Non-array signatures (llama.cpp / gpt-oss field names) are not details.
        assert_eq!(
            parse_openai_reasoning_details(Some("reasoning_content")),
            None
        );
        assert_eq!(parse_openai_reasoning_details(None), None);
    }

    /// A thinking block signature holding the details array is replayed as
    /// `reasoning_details` instead of a raw reasoning field.
    #[test]
    fn replay_prefers_thinking_signature_details() {
        let model = test_model();
        let details = vec![detail_summary("sum")];
        let signature = serde_json::to_string(&Value::Array(details.clone())).unwrap();
        let messages = vec![crate::types::Message::Assistant {
            content: vec![
                ContentBlock::Thinking {
                    thinking: "hidden".into(),
                    thinking_signature: Some(signature),
                    redacted: None,
                },
                ContentBlock::Text {
                    text: "answer".into(),
                    text_signature: None,
                },
            ],
            api: "openai-completions".into(),
            provider: "openrouter".into(),
            model: "m".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            provider_thinking_level: None,
            timestamp: 1,
        }];
        let out = convert_messages_for_test(&messages, &model);
        let assistant = out
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message");
        assert_eq!(assistant["reasoning_details"], json!(details));
        assert!(
            assistant.get("reasoning_content").is_none()
                && assistant.get("reasoning").is_none()
                && assistant.get("reasoning_text").is_none(),
            "raw reasoning field must be suppressed when details are present: {assistant}"
        );
    }

    /// Legacy shape: an encrypted detail stored on the tool call's
    /// `thought_signature` still replays.
    #[test]
    fn replay_falls_back_to_legacy_tool_call_signature() {
        let model = test_model();
        let legacy = serde_json::json!({
            "type": "reasoning.encrypted", "id": "r9", "data": "opaque"
        });
        let messages = vec![crate::types::Message::Assistant {
            content: vec![ContentBlock::ToolCall {
                id: "tc1".into(),
                name: "bash".into(),
                arguments: json!({}),
                thought_signature: Some(legacy.to_string()),
                namespace: None,
            }],
            api: "openai-completions".into(),
            provider: "openrouter".into(),
            model: "m".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            provider_thinking_level: None,
            timestamp: 1,
        }];
        let out = convert_messages_for_test(&messages, &model);
        let assistant = out
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message");
        assert_eq!(assistant["reasoning_details"], json!([legacy]));
    }

    fn test_model() -> crate::types::Model {
        crate::types::Model {
            input_limits: None,
            prompt_cache: None,
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: "openrouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            reasoning: true,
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

    fn convert_messages_for_test(
        messages: &[crate::types::Message],
        model: &crate::types::Model,
    ) -> Vec<Value> {
        let compat = get_compat(model);
        let context = crate::types::Context {
            system_prompt: None,
            messages: messages.to_vec(),
            tools: None,
        };
        super::convert_messages(
            model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .expect("convert_messages")
    }
}

// ============================================================================
// `reasoning_details` replay metadata (TS openai-completions helpers)
// ============================================================================

fn is_reasoning_detail_object(value: &Value) -> bool {
    value.is_object()
}

fn has_valid_common_reasoning_detail_fields(candidate: &serde_json::Map<String, Value>) -> bool {
    let id_ok = matches!(
        candidate.get("id"),
        None | Some(Value::Null) | Some(Value::String(_))
    );
    let format_ok = matches!(candidate.get("format"), None | Some(Value::String(_)));
    let index_ok = matches!(candidate.get("index"), None | Some(Value::Number(_)));
    id_ok && format_ok && index_ok
}

/// TS `isOpenAIReasoningDetail` — only well-formed `reasoning.summary` /
/// `reasoning.encrypted` / `reasoning.text` entries are replayed.
fn is_openai_reasoning_detail(detail: &Value) -> bool {
    if !is_reasoning_detail_object(detail) {
        return false;
    }
    let Some(obj) = detail.as_object() else {
        return false;
    };
    if !has_valid_common_reasoning_detail_fields(obj) {
        return false;
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("reasoning.summary") => obj.get("summary").map(Value::is_string).unwrap_or(false),
        Some("reasoning.encrypted") => obj.get("data").map(Value::is_string).unwrap_or(false),
        Some("reasoning.text") => {
            let text_ok = obj.get("text").map(Value::is_string).unwrap_or(false);
            let sig_ok = matches!(
                obj.get("signature"),
                None | Some(Value::Null) | Some(Value::String(_))
            );
            text_ok && sig_ok
        }
        _ => false,
    }
}

/// TS `parseOpenAIReasoningDetails`: a thinking block signature is the
/// serialized replay array.
fn parse_openai_reasoning_details(signature: Option<&str>) -> Option<Vec<Value>> {
    let signature = signature.filter(|s| !s.is_empty())?;
    let parsed: Value = serde_json::from_str(signature).ok()?;
    let array = parsed.as_array()?;
    if array.is_empty() || !array.iter().all(is_openai_reasoning_detail) {
        return None;
    }
    Some(array.clone())
}

/// TS `parseLegacyEncryptedReasoningDetail`: older builds stored a single
/// encrypted detail on the tool call's `thought_signature`.
fn parse_legacy_encrypted_reasoning_detail(signature: Option<&str>) -> Option<Value> {
    let signature = signature.filter(|s| !s.is_empty())?;
    let parsed: Value = serde_json::from_str(signature).ok()?;
    if !is_openai_reasoning_detail(&parsed) {
        return None;
    }
    let obj = parsed.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("reasoning.encrypted") {
        return None;
    }
    let id_ok = obj
        .get("id")
        .and_then(Value::as_str)
        .map(|id| !id.is_empty())
        .unwrap_or(false);
    let data_ok = obj
        .get("data")
        .and_then(Value::as_str)
        .map(|data| !data.is_empty())
        .unwrap_or(false);
    if id_ok && data_ok {
        Some(parsed)
    } else {
        None
    }
}

/// TS `appendOpenAIReasoningDetail`: consecutive `text`/`summary` deltas merge
/// into one logical entry; encrypted entries stay discrete.
fn append_openai_reasoning_detail(details: &mut Vec<Value>, detail: Value) {
    let detail_type = detail.get("type").and_then(Value::as_str).unwrap_or("");
    if let Some(last) = details.last_mut() {
        let last_type = last
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if detail_type == "reasoning.text" && last_type == "reasoning.text" {
            if let Some(last_obj) = last.as_object_mut() {
                let extra_text = detail.get("text").and_then(Value::as_str).unwrap_or("");
                let merged = format!(
                    "{}{}",
                    last_obj.get("text").and_then(Value::as_str).unwrap_or(""),
                    extra_text
                );
                last_obj.insert("text".to_string(), Value::String(merged));
                if last_obj
                    .get("signature")
                    .map(Value::is_null)
                    .unwrap_or(true)
                {
                    if let Some(sig) = detail.get("signature") {
                        if !sig.is_null() {
                            last_obj.insert("signature".to_string(), sig.clone());
                        }
                    }
                }
                fill_missing_common_reasoning_detail_fields(last_obj, detail.as_object());
                return;
            }
        }
        if detail_type == "reasoning.summary" && last_type == "reasoning.summary" {
            if let Some(last_obj) = last.as_object_mut() {
                let extra = detail.get("summary").and_then(Value::as_str).unwrap_or("");
                let merged = format!(
                    "{}{}",
                    last_obj
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    extra
                );
                last_obj.insert("summary".to_string(), Value::String(merged));
                fill_missing_common_reasoning_detail_fields(last_obj, detail.as_object());
                return;
            }
        }
    }
    details.push(detail);
}

fn fill_missing_common_reasoning_detail_fields(
    target: &mut serde_json::Map<String, Value>,
    source: Option<&serde_json::Map<String, Value>>,
) {
    let Some(source) = source else {
        return;
    };
    for key in ["id", "format", "index"] {
        let missing = match target.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => key != "id" && s.is_empty(),
            _ => false,
        };
        if missing {
            if let Some(value) = source.get(key) {
                if !value.is_null() {
                    target.insert(key.to_string(), value.clone());
                }
            }
        }
    }
}

// ============================================================================
// streamSimpleOpenAI
// ============================================================================

/// Stream a completion from `OpenAI` with simplified options.
#[must_use]
pub fn stream_simple_openai(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    // Route through the shared helper (match TS `buildBaseOptions`) so
    // hooks, `http_client`, `sampling_params`, `tool_choice`, `service_tier`,
    // `reasoning_effort` and `thinking_budgets` are preserved.
    let full_opts =
        crate::providers::simple_options::build_base_options(model, context, options, None);
    stream_openai(model, context, Some(&full_opts))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    // ============================================================
    // map_stop_reason tests
    // ============================================================

    fn test_model(provider: &str) -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "openai-completions".to_string(),
            provider: provider.to_string(),
            base_url: "https://example.com".to_string(),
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

    #[test]
    fn strict_mode_defaults_non_strict_for_unknown_endpoints() {
        // TS #9816: OpenAI compatibility alone does not imply strict tool
        // support; the generated catalog enables it explicitly for capable
        // built-ins, and unknown/custom endpoints default to non-strict.
        let mut custom = test_model("my-custom-provider");
        custom.base_url = "https://my-gateway.example.com/v1".to_string();
        assert!(!get_compat(&custom).supports_strict_mode);

        // Explicit compat metadata still enables strict.
        let mut tagged = test_model("my-custom-provider");
        tagged.base_url = "https://my-gateway.example.com/v1".to_string();
        tagged.compat = Some(crate::types::ModelCompat::OpenAICompletions(Box::new(
            crate::types::OpenAICompletionsCompat {
                supports_strict_mode: Some(true),
                ..Default::default()
            },
        )));
        assert!(get_compat(&tagged).supports_strict_mode);
    }

    #[test]
    fn test_normalize_tool_call_id_pipe_sanitizes() {
        // Special chars in the item id are replaced with underscores
        let model = test_model("opencode");
        let id = "call_1|item+with/special=chars";
        let normalized = normalize_tool_call_id(id, &model);
        assert_eq!(normalized, "call_1_item_with_special_chars");
    }

    #[test]
    fn test_normalize_tool_call_id_pipe_long_hashes() {
        // Combined id over 40 chars: prefix + 8-char hash
        let model = test_model("opencode");
        let id =
            "call_very_long_call_id_1234567890|item_very_long_item_id_abcdefghijklmnopqrstuvwxyz";
        let normalized = normalize_tool_call_id(id, &model);
        assert!(
            normalized.len() <= 40,
            "normalized id too long: {normalized}"
        );
        // prefix = call_id truncated to 40 - 8 (hash) - 1 (separator) = 31 chars
        assert!(normalized.starts_with("call_very_long_call_id_12345678_"));
    }

    #[test]
    fn test_normalize_tool_call_id_openai_truncates() {
        // openai provider: truncate to 40 chars
        let model = test_model("openai");
        let long_id = "a".repeat(100);
        let normalized = normalize_tool_call_id(&long_id, &model);
        assert_eq!(normalized.len(), 40);
    }

    #[test]
    fn test_map_stop_reason_stop() {
        assert_eq!(map_stop_reason("stop"), (StopReason::Stop, None));
        assert_eq!(map_stop_reason("end"), (StopReason::Stop, None));
    }

    #[test]
    fn test_map_stop_reason_length() {
        assert_eq!(map_stop_reason("length"), (StopReason::Length, None));
    }

    #[test]
    fn test_map_stop_reason_tool_calls() {
        assert_eq!(map_stop_reason("tool_calls"), (StopReason::ToolUse, None));
        assert_eq!(
            map_stop_reason("function_call"),
            (StopReason::ToolUse, None)
        );
    }

    #[test]
    fn test_map_stop_reason_unknown() {
        assert_eq!(
            map_stop_reason("unknown"),
            (
                StopReason::Error,
                Some("Provider finish_reason: unknown".to_string())
            )
        );
    }

    // ============================================================
    // convert_messages tests
    // ============================================================

    fn make_test_model() -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "gpt-4o".into(),
            name: "GPT-4o".into(),
            api: "openai-completions".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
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
    fn test_convert_messages_user() {
        let model = make_test_model();
        let compat = get_compat(&model);
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User {
                content: vec![ContentBlock::text("Hello")],
                timestamp: 1000,
            }],
            tools: None,
        };
        let converted = convert_messages(
            &model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "Hello");
    }

    #[test]
    fn test_convert_messages_system_prompt_uses_developer_role_for_reasoning() {
        let mut model = make_test_model();
        model.reasoning = true;
        let compat = get_compat(&model);
        let context = Context {
            system_prompt: Some("You are helpful".into()),
            messages: vec![Message::User {
                content: vec![ContentBlock::text("Hi")],
                timestamp: 1000,
            }],
            tools: None,
        };
        let converted = convert_messages(
            &model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0]["role"], "developer");
        assert_eq!(converted[0]["content"], "You are helpful");
    }

    #[test]
    fn test_convert_messages_assistant_with_tool_calls() {
        let model = make_test_model();
        let compat = get_compat(&model);
        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant {
                provider_thinking_level: None,
                content: vec![ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "get_weather".into(),
                    arguments: serde_json::json!({"city": "NYC"}),
                    thought_signature: None,
                    namespace: None,
                }],
                api: "openai-completions".into(),
                provider: "openai".into(),
                model: "gpt-4o".into(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 1000,
            }],
            tools: None,
        };
        let converted = convert_messages(
            &model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["role"], "assistant");
        let tcs = converted[0]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0]["function"]["name"], "get_weather");
        assert_eq!(tcs[0]["function"]["arguments"], "{\"city\":\"NYC\"}");
    }

    #[test]
    fn test_convert_messages_thinking_uses_signature_field() {
        let mut model = make_test_model();
        model.provider = "deepseek".into();
        let compat = get_compat(&model);
        assert!(compat.requires_reasoning_content_on_assistant_messages);
        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant {
                provider_thinking_level: None,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "reasoning text".into(),
                        thinking_signature: Some("reasoning_content".into()),
                        redacted: None,
                    },
                    ContentBlock::text("answer"),
                ],
                api: "openai-completions".into(),
                provider: "deepseek".into(),
                model: "deepseek-r1".into(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 1000,
            }],
            tools: None,
        };
        let converted = convert_messages(
            &model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(converted[0]["role"], "assistant");
        assert_eq!(converted[0]["content"], "answer");
        assert_eq!(converted[0]["reasoning_content"], "reasoning text");
    }

    #[test]
    fn test_convert_messages_ignores_unknown_thinking_signature_field() {
        // v0.87.1 only injects `reasoning`, `reasoning_content`, or
        // `reasoning_text`; an arbitrary signature must not become an
        // assistant-message key.
        let mut model = make_test_model();
        model.provider = "deepseek".into();
        let compat = get_compat(&model);
        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant {
                provider_thinking_level: None,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "reasoning text".into(),
                        thinking_signature: Some("custom_reasoning_field".into()),
                        redacted: None,
                    },
                    ContentBlock::text("answer"),
                ],
                api: "openai-completions".into(),
                provider: "deepseek".into(),
                model: "deepseek-r1".into(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 1000,
            }],
            tools: None,
        };
        let converted = convert_messages(
            &model,
            &context,
            &compat,
            &std::collections::HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(converted[0]["role"], "assistant");
        assert_eq!(converted[0]["content"], "answer");
        assert!(converted[0].get("custom_reasoning_field").is_none());
    }

    #[test]
    fn test_detect_compat_max_tokens_field() {
        // Together/baseUrl detection drives max_tokens vs max_completion_tokens.
        let mut model = make_test_model();
        model.provider = "together".into();
        let compat = get_compat(&model);
        assert_eq!(compat.max_tokens_field, "max_tokens");
        model.provider = "openai".into();
        model.base_url = "https://api.openai.com/v1".into();
        let compat = get_compat(&model);
        assert_eq!(compat.max_tokens_field, "max_completion_tokens");
    }

    #[test]
    fn test_detect_compat_openrouter_session_affinity() {
        let mut model = make_test_model();
        model.provider = "openrouter".into();
        model.base_url = "https://openrouter.ai/api/v1".into();
        let compat = get_compat(&model);
        assert_eq!(compat.session_affinity_format, "openrouter");
        // Anthropic models via openrouter use anthropic cache-control format.
        model.id = "anthropic/claude-3.5-sonnet".into();
        let compat = get_compat(&model);
        assert_eq!(compat.cache_control_format.as_deref(), Some("anthropic"));
    }

    #[test]
    fn test_get_compat_explicit_overrides_detected() {
        let mut model = make_test_model();
        model.provider = "together".into();
        model.compat = Some(crate::types::ModelCompat::OpenAICompletions(Box::new(
            crate::types::OpenAICompletionsCompat {
                max_tokens_field: Some("max_completion_tokens".into()),
                ..Default::default()
            },
        )));
        let compat = get_compat(&model);
        assert_eq!(compat.max_tokens_field, "max_completion_tokens");
        // Other detected values still apply.
        assert_eq!(compat.session_affinity_format, "openai");
    }

    // ============================================================
    // convert_tools tests
    // ============================================================

    #[test]
    fn test_convert_tools() {
        let model = make_test_model();
        let compat = get_compat(&model);
        let tools = vec![Tool {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            constrained_sampling: None,
        }];
        let converted = convert_tools(&tools, &compat).unwrap();
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["type"], "function");
        assert_eq!(converted[0]["function"]["name"], "read");
    }

    /// 回归保护：grammar 无可用变体时错误必须传播（对齐 TS 抛错，流化为
    /// stream error 走事件流），而不是静默跳过工具定义。
    #[test]
    fn test_convert_tools_grammar_error_propagates() {
        let model = make_test_model();
        let mut compat = get_compat(&model);
        compat.supports_openai_grammar_tools = true;
        let tools = vec![Tool {
            name: "weird".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            constrained_sampling: Some(crate::types::ConstrainedSamplingConfig::Grammar {
                variants: crate::types::GrammarVariants {
                    openai_lark: None,
                    openai_regex: None,
                },
            }),
        }];
        let err = convert_tools(&tools, &compat).unwrap_err();
        assert!(
            err.contains("no supported grammar variant"),
            "unexpected error: {err}"
        );
    }

    /// 回归保护：strict json_schema 必须但不受支持时错误传播（TS
    /// `resolveJsonSchemaStrictSampling` 抛错），不能 eprintln + 静默降级。
    #[test]
    fn test_convert_tools_strict_schema_is_closed_and_all_required() {
        let model = make_test_model();
        let mut compat = get_compat(&model);
        compat.supports_strict_mode = true;
        let tools = vec![Tool {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "number"}
                },
                "required": ["path"]
            }),
            constrained_sampling: Some(crate::types::ConstrainedSamplingConfig::JsonSchema {
                strict: crate::types::JsonSchemaStrict::Prefer,
            }),
        }];
        let converted = convert_tools(&tools, &compat).unwrap();
        let function = &converted[0]["function"];
        assert_eq!(function["strict"], serde_json::json!(true));
        assert_eq!(
            function["parameters"]["additionalProperties"],
            serde_json::json!(false)
        );
        assert_eq!(
            function["parameters"]["required"],
            serde_json::json!(["path", "offset"])
        );
        assert_eq!(
            function["parameters"]["properties"]["offset"],
            serde_json::json!({"anyOf": [{"type": "number"}, {"type": "null"}]})
        );
        assert_eq!(
            function["parameters"]["properties"]["path"],
            serde_json::json!({"type": "string"})
        );
    }

    #[test]
    fn test_convert_tools_strict_require_unsupported_propagates() {
        let model = make_test_model();
        let mut compat = get_compat(&model);
        compat.supports_strict_mode = false;
        let tools = vec![Tool {
            name: "strictly".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            constrained_sampling: Some(crate::types::ConstrainedSamplingConfig::JsonSchema {
                strict: crate::types::JsonSchemaStrict::Require,
            }),
        }];
        let err = convert_tools(&tools, &compat).unwrap_err();
        assert!(
            err.contains("requires JSON-schema"),
            "unexpected error: {err}"
        );
    }

    /// 回归保护：grammar 工具调用的 input 参数缺失时错误传播（TS
    /// `getGrammarToolInput` 抛错），不能 eprintln + 空字符串降级。
    #[test]
    fn test_convert_messages_grammar_input_missing_propagates() {
        let model = make_test_model();
        let compat = get_compat(&model);
        let mut grammar_properties = std::collections::HashMap::new();
        grammar_properties.insert("grammar_tool".to_string(), "input".to_string());
        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant {
                provider_thinking_level: None,
                content: vec![ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "grammar_tool".into(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                    namespace: None,
                }],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                diagnostics: None,
                response_id: None,
                response_model: None,
                timestamp: 1000,
            }],
            tools: None,
        };
        let err =
            convert_messages(&model, &context, &compat, &grammar_properties, false).unwrap_err();
        assert!(
            err.contains("requires argument \"input\""),
            "unexpected error: {err}"
        );
    }

    // ============================================================
    // chat-template kwargs / thinking params tests (#12)
    // ============================================================

    #[test]
    fn test_chat_template_kwargs_thinking() {
        // vLLM/HF chat-template models (#12): `chat_template_kwargs` with a
        // `$var: "thinking.enabled"` placeholder resolves to the reasoning
        // effort presence, and `omitWhenOff` drops the kwarg when off.
        let model = make_test_model();
        let kwargs = serde_json::json!({
            "enable_thinking": { "$var": "thinking.enabled" },
            "preserve_thinking": true,
            "effort_hint": { "omitWhenOff": true },
        });
        let values = kwargs.as_object().unwrap().clone();

        // reasoning effort present → enable_thinking=true, effort_hint included.
        let opts = StreamOptions {
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let resolved = build_chat_template_values(&model, Some(&opts), &values).unwrap();
        assert_eq!(resolved["enable_thinking"], true);
        assert_eq!(resolved["preserve_thinking"], true);
        assert!(resolved.contains_key("effort_hint"));

        // reasoning effort off → enable_thinking=false, effort_hint omitted.
        let opts = StreamOptions::default();
        let resolved = build_chat_template_values(&model, Some(&opts), &values).unwrap();
        assert_eq!(resolved["enable_thinking"], false);
        assert!(!resolved.contains_key("effort_hint"));
    }

    #[test]
    fn test_thinking_params_chat_template_format() {
        // compat.thinkingFormat="chat-template" emits chat_template_kwargs.
        let mut model = make_test_model();
        model.reasoning = true;
        model.compat = Some(crate::types::ModelCompat::OpenAICompletions(Box::new(
            crate::types::OpenAICompletionsCompat {
                thinking_format: Some("chat-template".into()),
                chat_template_kwargs: Some({
                    let mut m = serde_json::Map::new();
                    m.insert(
                        "enable_thinking".into(),
                        serde_json::json!({ "$var": "thinking.enabled" }),
                    );
                    m
                }),
                ..Default::default()
            },
        )));
        let compat = get_compat(&model);
        let mut body = serde_json::Map::new();
        let opts = StreamOptions {
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        apply_thinking_params(&model, Some(&opts), &compat, &mut body);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    }

    #[test]
    fn test_thinking_params_openai_reasoning_effort() {
        // Default "openai" format emits reasoning_effort, mapped through the
        // model's thinking level map.
        let mut model = make_test_model();
        model.reasoning = true;
        let mut map = std::collections::HashMap::new();
        map.insert("high".to_string(), Some("reasoning_high".to_string()));
        map.insert("off".to_string(), Some("none".to_string()));
        model.thinking_level_map = Some(map);
        let compat = get_compat(&model);
        let mut body = serde_json::Map::new();
        let opts = StreamOptions {
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        apply_thinking_params(&model, Some(&opts), &compat, &mut body);
        assert_eq!(body["reasoning_effort"], "reasoning_high");

        // Off (no effort) emits the mapped "off" value.
        let mut body = serde_json::Map::new();
        apply_thinking_params(&model, None, &compat, &mut body);
        assert_eq!(body["reasoning_effort"], "none");
    }

    #[test]
    fn test_thinking_params_zai_format() {
        let mut model = make_test_model();
        model.reasoning = true;
        model.provider = "zai".into();
        let compat = get_compat(&model);
        assert_eq!(compat.thinking_format, "zai");
        let mut body = serde_json::Map::new();
        let opts = StreamOptions {
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        apply_thinking_params(&model, Some(&opts), &compat, &mut body);
        assert_eq!(body["thinking"]["type"], "enabled");
        // zai doesn't support reasoning_effort per detectCompat.
        assert!(!body.contains_key("reasoning_effort"));
    }

    // ============================================================
    // parse_openai_sse_chunk tests
    // ============================================================

    #[test]
    fn test_parse_sse_chunk_data_line() {
        let chunk = parse_openai_sse_chunk(
            r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#,
        );
        assert!(chunk.is_some());
        let val = chunk.unwrap();
        assert_eq!(val["id"], "chatcmpl-123");
    }

    #[test]
    fn test_parse_sse_chunk_done() {
        let chunk = parse_openai_sse_chunk("data: [DONE]");
        assert!(chunk.is_none());
    }

    #[test]
    fn test_parse_sse_chunk_comment() {
        assert!(parse_openai_sse_chunk(": comment").is_none());
    }

    // ============================================================
    // parse_chunk_usage tests
    // ============================================================

    #[test]
    fn test_parse_chunk_usage() {
        let usage_json = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "total_tokens": 150,
            "prompt_tokens_details": {"cached_tokens": 20}
        });
        let usage = parse_chunk_usage(&usage_json);
        // input excludes cache-read tokens (mirrors TS parseChunkUsage)
        assert_eq!(usage.input, 80);
        assert_eq!(usage.output, 50);
        assert_eq!(usage.total_tokens, 150);
        assert_eq!(usage.cache_read, 20);
        assert_eq!(usage.cache_write, 0);
        assert_eq!(usage.reasoning, Some(0));
    }

    #[test]
    fn test_parse_chunk_usage_cache_write_and_reasoning() {
        let usage_json = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "prompt_tokens_details": {
                "cached_tokens": 20,
                "cache_write_tokens": 10
            },
            "completion_tokens_details": {"reasoning_tokens": 30}
        });
        let usage = parse_chunk_usage(&usage_json);
        assert_eq!(usage.input, 70);
        assert_eq!(usage.cache_read, 20);
        assert_eq!(usage.cache_write, 10);
        assert_eq!(usage.reasoning, Some(30));
        assert_eq!(usage.total_tokens, 150);
    }

    #[test]
    fn test_parse_chunk_usage_prompt_cache_hit_fallback() {
        // OpenRouter-style providers emit prompt_cache_hit_tokens instead of
        // prompt_tokens_details.cached_tokens.
        let usage_json = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "prompt_cache_hit_tokens": 20
        });
        let usage = parse_chunk_usage(&usage_json);
        assert_eq!(usage.input, 80);
        assert_eq!(usage.cache_read, 20);
    }
}

#[cfg(test)]
mod abort_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use futures::StreamExt;

    fn abort_test_model(addr: &str) -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "openai-completions".to_string(),
            provider: "ollama".to_string(),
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

    /// Aborting mid-stream must interrupt the SSE read immediately and mark
    /// the message `StopReason::Aborted` (matching TS openai-completions:
    /// `output.stopReason = signal.aborted ? "aborted" : "error"`).
    ///
    /// Regression guard: the old code only polled the signal per SSE chunk,
    /// so an abort while the stream was idle (no new chunk) never fired — the
    /// stream ran to completion and the message was marked `Error` instead of
    /// `Aborted`, which then triggered compaction on the next turn.
    #[tokio::test]
    async fn abort_interrupts_idle_sse_stream_and_marks_aborted() {
        // Mock server: send one thinking chunk, then hold the connection open
        // (no more data) so the SSE read blocks — exactly the "idle stream"
        // case where the old per-chunk poll never fired.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let body = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"},\"index\":0}]}\n\n";
            // No Content-Length: the connection stays open after the chunk so
            // the SSE read blocks (idle stream) until the client aborts.
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{}",
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
            // Hold the connection open — never send more data, never close.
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
        let mut stream = stream_openai(&model, &context, Some(&opts));

        // Wait until the first (thinking) chunk arrives, proving the stream is
        // mid-flight and now idle.
        let mut saw_thinking = false;
        for _ in 0..100 {
            match tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await {
                Ok(Some(AssistantMessageEvent::ThinkingStart { .. }))
                | Ok(Some(AssistantMessageEvent::ThinkingDelta { .. })) => {
                    saw_thinking = true;
                    break;
                }
                Ok(Some(ev)) => eprintln!("unexpected event: {ev:?}"),
                Ok(None) => panic!("stream ended before abort"),
                Err(_) => {}
            }
        }
        assert!(saw_thinking, "must receive the thinking chunk first");

        // Abort while the stream is idle (blocked on the next SSE chunk).
        tx.send(true).unwrap();

        // The stream must terminate promptly with an Error(Aborted) message.
        // (The first reasoning chunk now emits thinking_start + thinking_delta,
        // so drain any already-buffered delta before the terminal event.)
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match stream.next().await {
                    Some(ev @ AssistantMessageEvent::Error { .. }) => break ev,
                    Some(_) => continue,
                    None => panic!("stream ended without an Error event after abort"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("abort must interrupt the idle stream within 5s"));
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
        let mut stream = stream_openai(&model, &context, Some(&opts));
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

    /// v0.87.1 `ensureThinkingBlock` + `thinking_delta`: the first reasoning
    /// chunk is emitted as an empty `thinking_start` followed by a
    /// `thinking_delta`, not folded into the start event.
    #[tokio::test]
    async fn first_reasoning_chunk_emits_start_then_delta() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = AsyncReadExt::read(&mut socket, &mut buf).await;
            let body = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"},\"index\":0}]}\n\ndata: [DONE]\n\n";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
            let _ = AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
        });

        let model = abort_test_model(&addr.to_string());
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            ..Default::default()
        };
        let mut stream = stream_openai(&model, &context, Some(&opts));

        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }

        let start_index = events
            .iter()
            .position(|e| matches!(e, AssistantMessageEvent::ThinkingStart { .. }))
            .expect("thinking_start");
        let delta_index = events
            .iter()
            .position(|e| matches!(e, AssistantMessageEvent::ThinkingDelta { .. }))
            .expect("thinking_delta");
        assert!(start_index < delta_index);
        match &events[start_index] {
            AssistantMessageEvent::ThinkingStart { partial, .. } => match &partial.content[0] {
                ContentBlock::Thinking { thinking, .. } => assert!(thinking.is_empty()),
                _ => panic!("expected thinking block"),
            },
            _ => unreachable!(),
        }
        match &events[delta_index] {
            AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                assert_eq!(delta, "thinking...");
            }
            _ => unreachable!(),
        }
    }

    /// An idle SSE stream (no data for `timeout_ms`) must terminate with a
    /// retryable `Error` instead of hanging forever (matching TS
    /// `httpIdleTimeoutMs` → undici `bodyTimeout`). Regression guard: the
    /// providers previously accepted `timeout_ms` but never applied it, so a
    /// stalled upstream hung indefinitely.
    #[tokio::test]
    async fn idle_timeout_interrupts_idle_sse_stream_and_marks_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let body = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"},\"index\":0}]}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{}",
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
            // Hold the connection open (idle stream).
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let model = abort_test_model(&addr.to_string());
        let context = Context {
            system_prompt: Some("You are helpful".into()),
            messages: vec![],
            tools: None,
        };
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            // Short idle timeout so the test is fast.
            timeout_ms: Some(200),
            ..Default::default()
        };
        let mut stream = stream_openai(&model, &context, Some(&opts));

        let mut saw_thinking = false;
        let mut error: Option<AssistantMessage> = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await {
                Ok(Some(AssistantMessageEvent::ThinkingStart { .. }))
                | Ok(Some(AssistantMessageEvent::ThinkingDelta { .. })) => saw_thinking = true,
                Ok(Some(AssistantMessageEvent::Error { reason, error: e })) => {
                    assert_eq!(reason, StopReason::Error);
                    error = Some(e);
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(saw_thinking, "must receive the thinking chunk first");
        let error = error.expect("idle timeout must yield Error");
        assert_eq!(error.stop_reason, StopReason::Error);
        let msg = error.error_message.unwrap_or_default();
        assert!(msg.contains("timed out"), "message was: {msg}");
    }

    /// TS #8607: `tool_choice` must be omitted when no tools are provided.
    #[tokio::test]
    async fn tool_choice_omitted_without_tools() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_srv = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = AsyncReadExt::read(&mut socket, &mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            if let Some(idx) = req.find("\r\n\r\n") {
                *captured_srv.lock().unwrap() = Some(req[idx + 4..].to_string());
            }
            let body = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{},\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
            let _ = AsyncWriteExt::write_all(&mut socket, resp.as_bytes()).await;
        });

        let model = Model {
            input_limits: None,
            prompt_cache: None,
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: format!("http://{addr}/v1"),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            cost: crate::types::ModelCost::default(),
            context_window: 128_000,
            max_tokens: 4096,
            sampling_params: None,
            headers: None,
            compat: None,
        };
        let context = Context {
            system_prompt: None,
            messages: vec![crate::types::Message::User {
                content: vec![crate::types::ContentBlock::text("hi")],
                timestamp: 0,
            }],
            tools: None,
        };
        let opts = StreamOptions {
            api_key: Some("test-key".into()),
            tool_choice: Some(crate::types::ToolChoice::Mode(
                crate::types::ToolChoiceMode::None,
            )),
            ..Default::default()
        };
        let _ = stream_openai(&model, &context, Some(&opts)).result().await;

        let body = captured.lock().unwrap().clone().unwrap_or_default();
        assert!(!body.is_empty(), "server captured a request body");
        assert!(
            !body.contains("\"tool_choice\""),
            "tool_choice omitted when no tools: {body}"
        );
    }
}
