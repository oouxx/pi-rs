#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use std::env;
use std::sync::{Arc, Mutex};

use pi_agent_core::agent::PromptInput;
use pi_agent_core::pi_ai_types::{
    AssistantMessageEvent, ContentBlock, Context, Message, Model, ModelCost, StopReason,
    ThinkingLevel,
};
use pi_agent_core::types::{AgentMessage, StreamFn};

use pi_coding_agent::core::model_registry::{ModelRegistry, ProviderConfig};
use pi_coding_agent::core::sdk::{create_agent_session, CreateAgentSessionOptions};

use pi_extension_api::{
    create_builtin_source_info, ExtensionContext, ExtensionRegistry, ExtensionUIContext,
    HookHandler, ToolCallOutput, ToolDefinition, ToolRegistry,
};

/// 测试用扩展：注册一个无副作用的工具，经 `handle_tool_call` 通过
/// `ctx.ui.notify` 回显参数（用来覆盖"扩展工具经 agent 工具链执行"和
/// "工具调用的 notify 打到替换后的 UI 上下文"两条路径）。
struct TestToolExtension;

const TEST_TOOL: &str = "test_echo";
const TEST_FAIL_TOOL: &str = "test_fail";

#[async_trait::async_trait]
impl HookHandler for TestToolExtension {
    fn name(&self) -> &str {
        "test-ext"
    }

    fn register_tools(&self, tools: &mut ToolRegistry) {
        tools.register(
            TEST_TOOL,
            ToolDefinition {
                name: TEST_TOOL.into(),
                label: Some("Test Echo".into()),
                description: "Echo the `text` parameter back (test-only).".into(),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"],
                })),
                ..Default::default()
            },
        );
        tools.register(
            TEST_FAIL_TOOL,
            ToolDefinition {
                name: TEST_FAIL_TOOL.into(),
                label: Some("Test Failure".into()),
                description: "Return a structured failed tool result (test-only).".into(),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                })),
                ..Default::default()
            },
        );
    }

    async fn handle_tool_call(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        ctx: &ExtensionContext,
        _invocation: &pi_extension_api::ToolInvocation,
    ) -> Option<ToolCallOutput> {
        if tool_name == TEST_FAIL_TOOL {
            return Some(ToolCallOutput {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "structured tool failure",
                })],
                details: Some(serde_json::json!({"kind": "test_failure"})),
                is_error: true,
                terminate: Some(true),
            });
        }
        if tool_name != TEST_TOOL {
            return None;
        }
        let text = params
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        (ctx.ui.notify)(
            &format!("test_echo ran: {text}"),
            &serde_json::json!({"level": "info"}),
        );
        Some(ToolCallOutput {
            content: vec![serde_json::json!({ "type": "text", "text": format!("echo: {text}") })],
            details: None,
            is_error: false,
            terminate: None,
        })
    }
}

/// Create an `ExtensionRegistry` with a test tool extension + the web_search
/// extension (exercises the extension-tool path alongside the built-in tools).
pub fn create_registry() -> ExtensionRegistry {
    let mut registry = ExtensionRegistry::new();
    registry.register(
        Box::new(TestToolExtension),
        create_builtin_source_info("test-ext"),
    );
    registry.register(
        Box::new(pi_extensions::web_search::WebSearchExtension::new()),
        create_builtin_source_info("web_search"),
    );
    registry
}

// ============================================================================
// OpenRouter LLM bridge (requires OPENROUTER_API_KEY + network)
// ============================================================================

fn require_api_key() -> String {
    env::var("OPENROUTER_API_KEY").expect("OPENROUTER_API_KEY must be set")
}

fn test_model_id() -> String {
    env::var("PI_TEST_MODEL").unwrap_or_else(|_| "poolside/laguna-m.1:free".to_string())
}

fn make_model() -> Model {
    let id = test_model_id();
    Model {
        input_limits: None,
        prompt_cache: None,
        id: id.clone(),
        name: format!("Test: {id}"),
        api: "openai-completions".to_string(),
        provider: "openrouter".to_string(),
        base_url: "https://openrouter.ai/api/v1".to_string(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128000,
        max_tokens: 4096,
        sampling_params: None,
        headers: None,
        compat: None,
    }
}

/// Build a real `StreamFn` that forwards to OpenRouter, preserving the tool
/// definitions so the LLM can see (and report) the available tools.
fn make_openrouter_stream_fn(api_key: &str) -> StreamFn {
    let key = api_key.to_string();
    Arc::new(
        move |model: Model,
              context: Context,
              _thinking_level: Option<ThinkingLevel>,
              _options: pi_agent_core::types::StreamFnOptions|
              -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            pi_agent_core::pi_ai_types::StreamResponse,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send,
            >,
        > {
            let key = key.clone();
            Box::pin(async move {
                let pi_model = pi_agent_core::pi_ai::types::Model {
                    input_limits: None,
                    prompt_cache: None,
                    id: model.id,
                    name: model.name,
                    api: model.api,
                    provider: model.provider,
                    base_url: model.base_url,
                    reasoning: model.reasoning,
                    thinking_level_map: model.thinking_level_map,
                    input: model.input,
                    cost: pi_agent_core::pi_ai::types::ModelCost {
                        input: model.cost.input,
                        output: model.cost.output,
                        cache_read: model.cost.cache_read,
                        cache_write: model.cost.cache_write,
                        tiers: vec![],
                    },
                    context_window: model.context_window,
                    max_tokens: model.max_tokens,
                    sampling_params: None,
                    headers: model.headers,
                    compat: None,
                };

                let pi_context = pi_agent_core::pi_ai::types::Context {
                    system_prompt: context.system_prompt,
                    messages: context
                        .messages
                        .iter()
                        .map(|m| match m {
                            Message::System {
                                content,
                                sections,
                                tools_added,
                                tools_removed,
                                timestamp,
                            } => pi_agent_core::pi_ai::types::Message::System {
                                content: content.clone(),
                                sections: sections.clone(),
                                tools_added: tools_added.clone(),
                                tools_removed: tools_removed.clone(),
                                timestamp: *timestamp,
                            },
                            Message::User { content, timestamp } => {
                                pi_agent_core::pi_ai::types::Message::User {
                                    content: content.clone(),
                                    timestamp: *timestamp,
                                }
                            }
                            Message::Assistant {
                                content,
                                api,
                                provider,
                                model,
                                timestamp,
                                ..
                            } => pi_agent_core::pi_ai::types::Message::Assistant {
                                provider_thinking_level: None,
                                content: content.clone(),
                                api: api.clone(),
                                provider: provider.clone(),
                                model: model.clone(),
                                response_model: None,
                                response_id: None,
                                diagnostics: None,
                                usage: pi_agent_core::pi_ai::types::Usage::default(),
                                stop_reason: pi_agent_core::pi_ai::types::StopReason::Stop,
                                error_message: None,
                                timestamp: *timestamp,
                            },
                            Message::ToolResult {
                                tool_call_id,
                                tool_name,
                                content,
                                details,
                                is_error,
                                usage,
                                timestamp,
                            } => pi_agent_core::pi_ai::types::Message::ToolResult {
                                tool_call_id: tool_call_id.clone(),
                                tool_name: tool_name.clone(),
                                content: content.clone(),
                                details: details.clone(),
                                is_error: *is_error,
                                usage: usage.clone(),
                                timestamp: *timestamp,
                            },
                        })
                        .collect(),
                    // Forward the tool definitions so the LLM can see them.
                    tools: context.tools.map(|tools| {
                        tools
                            .iter()
                            .map(|t| pi_agent_core::pi_ai::types::Tool {
                                name: t.name.clone(),
                                description: t.description.clone(),
                                parameters: t.parameters.clone(),
                                constrained_sampling: None,
                            })
                            .collect()
                    }),
                };

                let stream_opts = pi_agent_core::pi_ai::types::StreamOptions {
                    api_key: Some(key),
                    ..Default::default()
                };

                let event_stream =
                    pi_agent_core::pi_ai::stream::stream(&pi_model, &pi_context, Some(stream_opts));

                use futures::StreamExt;
                let converted: pi_agent_core::pi_ai_types::StreamResponse =
                    Box::new(event_stream.map(|event| match event {
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::Start { partial } => {
                            AssistantMessageEvent::Start {
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            }
                        }
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::TextStart {
                            content_index,
                            partial,
                        } => AssistantMessageEvent::TextStart {
                            content_index,
                            partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                        },
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::TextDelta {
                            content_index,
                            delta,
                            partial,
                        } => AssistantMessageEvent::TextDelta {
                            content_index,
                            delta,
                            partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                        },
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::TextEnd {
                            content_index,
                            content,
                            partial,
                        } => AssistantMessageEvent::TextEnd {
                            content_index,
                            content,
                            partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                        },
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::Done {
                            reason,
                            message,
                        } => AssistantMessageEvent::Done {
                            reason: match reason {
                                pi_agent_core::pi_ai::types::StopReason::Stop => StopReason::Stop,
                                pi_agent_core::pi_ai::types::StopReason::ToolUse => {
                                    StopReason::ToolUse
                                }
                                pi_agent_core::pi_ai::types::StopReason::Aborted => {
                                    StopReason::Aborted
                                }
                                _ => StopReason::Error,
                            },
                            message: convert_msg(message),
                        },
                        pi_agent_core::pi_ai::types::AssistantMessageEvent::Error {
                            reason: _,
                            error,
                        } => AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: convert_msg(error),
                        },
                        other => match other {
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ThinkingStart {
                                content_index,
                                partial,
                            } => AssistantMessageEvent::ThinkingStart {
                                content_index,
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ThinkingDelta {
                                content_index,
                                delta,
                                partial,
                            } => AssistantMessageEvent::ThinkingDelta {
                                content_index,
                                delta,
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ThinkingEnd {
                                content_index,
                                content,
                                partial,
                            } => AssistantMessageEvent::ThinkingEnd {
                                content_index,
                                content,
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ToolCallStart {
                                content_index,
                                partial,
                            } => AssistantMessageEvent::ToolCallStart {
                                content_index,
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ToolCallDelta {
                                content_index,
                                delta,
                                partial,
                            } => AssistantMessageEvent::ToolCallDelta {
                                content_index,
                                delta,
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            pi_agent_core::pi_ai::types::AssistantMessageEvent::ToolCallEnd {
                                content_index,
                                tool_call,
                                partial,
                            } => AssistantMessageEvent::ToolCallEnd {
                                content_index,
                                tool_call: pi_agent_core::pi_ai_types::ToolCall {
                                    type_field: "toolCall".to_string(),
                                    id: tool_call.id,
                                    name: tool_call.name,
                                    arguments: tool_call.arguments,
                                    thought_signature: None,
                                    namespace: None,
                                },
                                partial: std::sync::Arc::new(convert_msg((*partial).clone())),
                            },
                            _ => AssistantMessageEvent::Error {
                                reason: StopReason::Error,
                                error: convert_msg(pi_agent_core::pi_ai::types::AssistantMessage {
                                    provider_thinking_level: None,
                                    content: vec![],
                                    api: String::new(),
                                    provider: String::new(),
                                    model: String::new(),
                                    response_model: None,
                                    response_id: None,
                                    diagnostics: None,
                                    usage: pi_agent_core::pi_ai::types::Usage::default(),
                                    stop_reason: pi_agent_core::pi_ai::types::StopReason::Error,
                                    error_message: Some("Unknown event".into()),
                                    raw_stop_reason: None,
                                    end_turn: None,
                                    timestamp: 0,
                                    deferred: None,
                                }),
                            },
                        },
                    }));

                Ok(converted)
            })
        },
    )
}

fn convert_msg(
    msg: pi_agent_core::pi_ai::types::AssistantMessage,
) -> pi_agent_core::pi_ai_types::AssistantMessage {
    pi_agent_core::pi_ai_types::AssistantMessage {
        provider_thinking_level: None,
        content: msg
            .content
            .iter()
            .map(|cb| match cb {
                pi_agent_core::pi_ai::types::ContentBlock::Text {
                    text,
                    text_signature,
                } => ContentBlock::Text {
                    text: text.clone(),
                    text_signature: text_signature.clone(),
                },
                pi_agent_core::pi_ai::types::ContentBlock::Thinking {
                    thinking,
                    thinking_signature,
                    redacted,
                } => ContentBlock::Thinking {
                    thinking: thinking.clone(),
                    thinking_signature: thinking_signature.clone(),
                    redacted: *redacted,
                },
                pi_agent_core::pi_ai::types::ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature,
                    namespace,
                } => ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signature: thought_signature.clone(),
                    namespace: namespace.clone(),
                },
                pi_agent_core::pi_ai::types::ContentBlock::Image { data, mime_type } => {
                    ContentBlock::Image {
                        data: data.clone(),
                        mime_type: mime_type.clone(),
                    }
                }
            })
            .collect(),
        api: msg.api,
        provider: msg.provider,
        model: msg.model,
        response_model: msg.response_model,
        response_id: msg.response_id,
        diagnostics: msg.diagnostics,
        usage: msg.usage,
        stop_reason: msg.stop_reason,
        error_message: msg.error_message,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: msg.timestamp,

        deferred: None,
    }
}

// ============================================================================
// Tests
// ============================================================================

#[tokio::test]
async fn test_create_agent_session_with_extension() {
    let ext_registry = create_registry();
    // 临时目录隔离 agent_dir，避免测试污染 ~/.pi-rs/agent。
    let tmp = tempfile::tempdir().expect("tempdir");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(make_model()),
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
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: true,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");
    assert!(session.get_extension_registry().is_some());
    let active_tool_names = session.get_active_tool_names().await;
    println!("[dbg] active tools: {:#?}", active_tool_names);
    let all_tools = session.get_all_tools();
    println!(
        "[dbg] all tools: {:#?}",
        all_tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );

    // Find and invoke the extension tool through the active tool list — proves
    // extension tools run on the same agent tool chain and return structured
    // output.
    let agent_state = session.get_agent().state().await;
    let echo = agent_state
        .tools
        .iter()
        .find(|t| t.name == "test_echo")
        .expect("test_echo tool should be active");
    let params = serde_json::json!({ "text": "extension tool path" });
    let result = (echo.execute)("call-test-echo-1".to_string(), params, None, None)
        .await
        .expect("test_echo execute failed");
    let echo_text = text_of(&result);
    assert!(
        echo_text.contains("echo: extension tool path"),
        "unexpected test_echo result: {echo_text}"
    );
    println!("[dbg] test_echo result: {}", echo_text);

    // Failed extension outputs must preserve their structured result while
    // surfacing `is_error` to the agent loop.
    let fail = agent_state
        .tools
        .iter()
        .find(|t| t.name == TEST_FAIL_TOOL)
        .expect("test_fail tool should be active");
    let error = (fail.execute)(
        "call-test-fail-1".to_string(),
        serde_json::json!({}),
        None,
        None,
    )
    .await
    .expect_err("failed extension output must not be returned as success");
    let structured = error
        .downcast::<pi_agent_core::types::ToolExecutionError>()
        .expect("structured extension failure");
    assert_eq!(
        structured.result.details,
        serde_json::json!({"kind": "test_failure"})
    );
    assert_eq!(structured.result.terminate, Some(true));
    assert_eq!(text_of(&structured.result), "structured tool failure");
}

/// Join the text blocks of a tool result.
fn text_of(result: &pi_agent_core::types::AgentToolResult<serde_json::Value>) -> String {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Regression: interactive 模式在会话创建**之后**通过
/// `set_extension_ui_context` 替换扩展 UI。扩展工具调用走的
/// 是构造期捕获的共享 ExtensionContext，若只替换 `get_extension_context()`
/// 的 ui，notify 会落回默认 `eprintln!("[pi] ...")`，在 TUI raw mode 下
/// 直接打进备用屏幕/输入框。本测试断言工具调用路径的 notify 到达替换后
/// 的 UI 上下文。
#[tokio::test]
async fn test_extension_tool_notify_uses_swapped_ui_context() {
    let ext_registry = create_registry();
    let tmp = tempfile::tempdir().expect("tempdir");
    let (mut session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(make_model()),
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
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: true,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        // 模拟 interactive 模式：会话创建时不带 UI，之后才 swap。
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");

    // TUI 桥：notify 记录到内存而不是 eprintln。
    let notified: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let notified_for_closure = Arc::clone(&notified);
    let ui_ctx = ExtensionUIContext {
        notify: Arc::new(move |msg, _level| {
            notified_for_closure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(msg.to_string());
        }),
        ..ExtensionUIContext::noop()
    };
    session.set_extension_ui_context(ui_ctx);

    // 通过 agent 工具链执行扩展工具（与 TUI 中 LLM 调用扩展工具同路径）。
    let agent_state = session.get_agent().state().await;
    let echo = agent_state
        .tools
        .iter()
        .find(|t| t.name == "test_echo")
        .expect("test_echo tool should be active");
    let params = serde_json::json!({ "text": "swapped ui" });
    let result = (echo.execute)("call-test-echo-2".to_string(), params, None, None)
        .await
        .expect("test_echo execute failed");
    let text = text_of(&result);
    assert!(
        text.contains("echo: swapped ui"),
        "unexpected test_echo result: {text}"
    );

    let msgs = notified
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        msgs.iter().any(|m| m.contains("test_echo ran: swapped ui")),
        "extension tool notify did not reach the swapped UI context; got: {msgs:?}"
    );
}

#[tokio::test]
async fn test_session_builtin_bash_tool_exec() {
    let ext_registry = create_registry();
    // 临时目录隔离 agent_dir，避免测试污染 ~/.pi-rs/agent。
    let tmp = tempfile::tempdir().expect("tempdir");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(make_model()),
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
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: true,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");
    assert!(session.get_extension_registry().is_some());
    let active_tool_names = session.get_active_tool_names().await;
    println!("[dbg] active tools: {:#?}", active_tool_names);
    let all_tools = session.get_all_tools();
    println!(
        "[dbg] all tools: {:#?}",
        all_tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );

    // Find and invoke the `bash` built-in tool to run `ls`.
    let agent_state = session.get_agent().state().await;
    let bash = agent_state
        .tools
        .iter()
        .find(|t| t.name == "bash")
        .expect("bash tool should be active");
    let bash_params = serde_json::json!({ "command": "ls" });
    let bash_result = (bash.execute)("call-bash-1".to_string(), bash_params, None, None)
        .await
        .expect("bash execute failed");
    let bash_text = bash_result
        .content
        .iter()
        .filter_map(|c| {
            if let pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } = c {
                Some(text.clone())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    println!("[dbg] bash `ls` result:\n{}", bash_text);
    assert!(bash_text.contains("Cargo.toml"));
    assert!(bash_text.contains("tests"));
}

/// Ask the LLM what tools it has access to and assert the reply mentions the
/// built-in `bash` tool. Requires `OPENROUTER_API_KEY` and network access.
#[tokio::test]
#[ignore = "requires OPENROUTER_API_KEY and network"]
async fn test_llm_detect_builtin_tools() {
    let api_key = require_api_key();
    let ext_registry = create_registry();
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: None,
        model: Some(make_model()),
        thinking_level: Some("off".to_string()),
        scoped_models: None,
        no_tools: None,
        tools: None,
        exclude_tools: None,
        custom_prompt: None,
        append_system_prompt: None,
        session_name: None,
        stream_fn: Some(make_openrouter_stream_fn(&api_key)),
        convert_to_llm: None,
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: false,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");

    let active_tool_names = session.get_active_tool_names().await;
    println!("[dbg] active tools sent to LLM: {:#?}", active_tool_names);
    assert!(
        active_tool_names.contains(&"bash".to_string()),
        "bash must be in the active tool list before asking the LLM"
    );

    let messages = session
        .get_agent()
        .prompt(PromptInput::Text(
            "List the tools you currently have access to, one name per line.",
        ))
        .await
        .expect("agent prompt failed");

    let reply: String = messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Assistant { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");

    println!("[dbg] LLM reply:\n{}", reply);
    assert!(
        reply.to_lowercase().contains("bash"),
        "Expected LLM to report the built-in bash tool, but reply was: {reply}"
    );
}

/// Ask the LLM what tools it has access to and assert the reply mentions the
/// built-in `bash` tool. Requires `OPENROUTER_API_KEY` and network access.
#[tokio::test]
#[ignore = "requires OPENROUTER_API_KEY and network"]
async fn test_invoke_agent() {
    let api_key = require_api_key();
    let ext_registry = create_registry();
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: None,
        model: Some(make_model()),
        thinking_level: Some("off".to_string()),
        scoped_models: None,
        no_tools: None,
        tools: None,
        exclude_tools: None,
        custom_prompt: None,
        append_system_prompt: None,
        session_name: None,
        stream_fn: Some(make_openrouter_stream_fn(&api_key)),
        convert_to_llm: None,
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: false,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");

    let messages = session
        .get_agent()
        .prompt(PromptInput::Text("执行ls命令"))
        .await
        .expect("agent prompt failed");

    // Print all messages for debugging
    println!("[dbg] === All messages ({}) ===", messages.len());
    for (i, msg) in messages.iter().enumerate() {
        match msg {
            AgentMessage::Assistant { content, .. } => {
                println!("[dbg]   [{i}] Assistant ({} blocks):", content.len());
                for (j, block) in content.iter().enumerate() {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            println!("[dbg]     [{j}] Text: {text}");
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => {
                            println!(
                                "[dbg]     [{j}] ToolCall: id={id} name={name} args={arguments}"
                            );
                        }
                        ContentBlock::Thinking { thinking, .. } => {
                            println!("[dbg]     [{j}] Thinking: {thinking}");
                        }
                        _ => {
                            println!("[dbg]     [{j}] Other: {block:?}");
                        }
                    }
                }
            }
            AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                println!("[dbg]   [{i}] ToolResult: tool={tool_name} id={tool_call_id} is_error={is_error} text={text}");
            }
            AgentMessage::BashExecution {
                command,
                output,
                exit_code,
                ..
            } => {
                println!(
                    "[dbg]   [{i}] BashExecution: cmd={command} exit={exit_code:?} output={output}"
                );
            }
            _ => {
                println!("[dbg]   [{i}] Other: {msg:?}");
            }
        }
    }

    // Verify that the LLM made at least one tool call (bash with ls)
    let has_tool_call = messages.iter().any(|m| match m {
        AgentMessage::Assistant { content, .. } => content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCall { .. })),
        _ => false,
    });
    assert!(
        has_tool_call,
        "Expected at least one tool call in assistant messages"
    );

    // Verify that at least one tool result came back
    let has_tool_result = messages
        .iter()
        .any(|m| matches!(m, AgentMessage::ToolResult { .. }));
    assert!(has_tool_result, "Expected at least one tool result");
}

/// Build a deterministic, offline `StreamFn` that drives the multi-turn tool
/// communication test without hitting a real LLM. The agent loop + real
/// built-in `bash` tool are exercised end-to-end; only the assistant
/// responses are canned. This keeps the test repeatable (per the project
/// guideline that LLM-dependent tests should use recorded fixtures / mocks
/// rather than live network calls).
// The boxed-future return type mirrors `StreamFn` and is inherently verbose;
#[allow(clippy::type_complexity)]
fn make_mock_multi_turn_stream_fn() -> StreamFn {
    Arc::new(
        move |model: Model,
              context: Context,
              _thinking_level: Option<ThinkingLevel>,
              _options: pi_agent_core::types::StreamFnOptions|
              -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            pi_agent_core::pi_ai_types::StreamResponse,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send,
            >,
        > {
            Box::pin(async move {
                use pi_agent_core::pi_ai_types::{
                    assistant_message, text_block, tool_call_block, AssistantMessageEvent, Message,
                    StopReason, StreamResponse, Usage,
                };

                let api = model.api.clone();
                let provider = model.provider.clone();
                let model_id = model.id.clone();
                let now = chrono::Utc::now().timestamp_millis();

                // The agent loop calls stream_fn once per LLM turn. A turn that
                // ends with `StopReason::ToolUse` triggers tool execution and a
                // follow-up stream_fn call whose last context message is a
                // `ToolResult`. We branch on the last converted message so the
                // mock is order-independent and robust to extra steering
                // messages.
                let response = match context.messages.last() {
                    Some(Message::User { content, .. }) => {
                        let user_text: String = content
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Text { text, .. } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        if user_text.contains("创建") || user_text.contains("create") {
                            // Turn 1: create the file via `bash echo`.
                            assistant_message(
                                vec![tool_call_block(
                                    "call_echo_1".to_string(),
                                    "bash".to_string(),
                                    serde_json::json!({"command": "echo \"hello world\" > test.txt"}),
                                )],
                                api,
                                provider,
                                model_id,
                                Usage::default(),
                                StopReason::ToolUse,
                                now,
                            )
                        } else {
                            // Turn 2: read the file via `read` tool (different tool from turn 1).
                            assistant_message(
                                vec![tool_call_block(
                                    "call_read_1".to_string(),
                                    "read".to_string(),
                                    serde_json::json!({"path": "test.txt"}),
                                )],
                                api,
                                provider,
                                model_id,
                                Usage::default(),
                                StopReason::ToolUse,
                                now,
                            )
                        }
                    }
                    Some(Message::ToolResult { tool_name, .. }) => {
                        // After tool execution the assistant produces a final
                        // text response referencing the file content.
                        let text = if tool_name == "bash" || tool_name == "read" {
                            "The file test.txt contains: hello world".to_string()
                        } else {
                            "Done.".to_string()
                        };
                        assistant_message(
                            vec![text_block(text)],
                            api,
                            provider,
                            model_id,
                            Usage::default(),
                            StopReason::Stop,
                            now,
                        )
                    }
                    _ => assistant_message(
                        vec![text_block("Done.")],
                        api,
                        provider,
                        model_id,
                        Usage::default(),
                        StopReason::Stop,
                        now,
                    ),
                };

                let stop = response.stop_reason.clone();
                let event = AssistantMessageEvent::Done {
                    reason: stop,
                    message: response,
                };
                let stream: StreamResponse = Box::new(futures::stream::iter(vec![event]));
                Ok(stream)
            })
        },
    )
}

/// Multi-turn conversation test: send two related prompts and verify the agent
/// maintains context across turns. Also exercises tool-to-tool communication:
/// turn 1 creates a file (bash echo), turn 2 reads it back (read tool).
///
/// Uses a deterministic mock `StreamFn` (no network / API key required) so the
/// test is repeatable, while still exercising the real agent loop and the real
/// built-in `bash` tool.
#[tokio::test]
async fn test_multi_turn_tool_communication() {
    let ext_registry = create_registry();

    // Use a temp directory so file operations don't pollute the workspace.
    let tmp = tempfile::tempdir().expect("tempdir");
    let cwd = tmp.path().to_string_lossy().to_string();

    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: cwd.clone(),
        agent_dir: None,
        model: Some(make_model()),
        thinking_level: Some("off".to_string()),
        scoped_models: None,
        no_tools: None,
        tools: None,
        exclude_tools: None,
        custom_prompt: None,
        append_system_prompt: None,
        session_name: None,
        stream_fn: Some(make_mock_multi_turn_stream_fn()),
        convert_to_llm: None,
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: true,
        extension_registry: Some(ext_registry),
        cli_provider: None,
        cli_model: None,
        persist_session: false,
        session_file: Some(
            tmp.path()
                .join("test-session.jsonl")
                .to_string_lossy()
                .to_string(),
        ),
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");

    // ── Turn 1: create a file ──────────────────────────────────────────
    println!("[test] === Turn 1: create file ===");
    let turn1_messages = session
        .get_agent()
        .prompt(PromptInput::Text(&format!(
            "在目录 {} 下创建一个名为 test.txt 的文件，内容为 hello world，使用 bash 的 echo 命令",
            cwd
        )))
        .await
        .expect("turn 1 prompt failed");

    // Print turn 1 messages
    println!("[test] Turn 1 messages ({}):", turn1_messages.len());
    for (i, msg) in turn1_messages.iter().enumerate() {
        match msg {
            AgentMessage::Assistant { content, .. } => {
                for block in content.iter() {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            println!("[test]   [{i}] Assistant Text: {text}");
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => {
                            println!(
                                "[test]   [{i}] ToolCall: id={id} name={name} args={arguments}"
                            );
                        }
                        ContentBlock::Thinking { thinking, .. } => {
                            println!("[test]   [{i}] Thinking: {thinking}");
                        }
                        _ => {}
                    }
                }
            }
            AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                println!("[test]   [{i}] ToolResult: tool={tool_name} id={tool_call_id} is_error={is_error} text={text}");
            }
            AgentMessage::BashExecution {
                command,
                output,
                exit_code,
                ..
            } => {
                println!("[test]   [{i}] BashExecution: cmd={command} exit={exit_code:?} output={output}");
            }
            _ => {
                println!("[test]   [{i}] Other: {msg:?}");
            }
        }
    }

    // Verify turn 1 had a tool call (bash with echo)
    let turn1_tool_calls: Vec<&AgentMessage> = turn1_messages
        .iter()
        .filter(|m| {
            matches!(m, AgentMessage::Assistant { content, .. } if content.iter().any(|b| matches!(b, ContentBlock::ToolCall { name, .. } if name == "bash")))
        })
        .collect();
    assert!(
        !turn1_tool_calls.is_empty(),
        "Turn 1 should have a bash tool call to create the file"
    );

    // Verify turn 1 had a tool result (bash output)
    let turn1_tool_results: Vec<&AgentMessage> = turn1_messages
        .iter()
        .filter(|m| matches!(m, AgentMessage::ToolResult { .. }))
        .collect();
    assert!(
        !turn1_tool_results.is_empty(),
        "Turn 1 should have at least one tool result"
    );

    // Verify the file was actually created
    let file_path = std::path::Path::new(&cwd).join("test.txt");
    assert!(
        file_path.exists(),
        "File test.txt should exist after turn 1"
    );
    let content = std::fs::read_to_string(&file_path).expect("read test.txt");
    println!("[test] File content after turn 1: {content:?}");
    assert!(
        content.trim() == "hello world",
        "File should contain 'hello world', got {content:?}"
    );

    // ── Turn 2: read the file back ─────────────────────────────────────
    println!("[test] === Turn 2: read file ===");
    // Show the messages already in agent state before turn 2.
    let pre_messages = session.get_agent().messages().await;
    println!(
        "[test] Pre-turn-2 agent state messages ({})",
        pre_messages.len()
    );
    for (i, msg) in pre_messages.iter().enumerate() {
        match msg {
            AgentMessage::User { content, .. } => {
                let texts: Vec<&str> = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                println!("[test]   pre[{i}] User: {:?}", texts);
            }
            AgentMessage::Assistant {
                content,
                stop_reason,
                ..
            } => {
                let texts: Vec<&str> = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                println!(
                    "[test]   pre[{i}] Assistant: {:?} stop={:?}",
                    texts, stop_reason
                );
            }
            AgentMessage::ToolResult {
                tool_name,
                is_error,
                ..
            } => {
                println!(
                    "[test]   pre[{i}] ToolResult: tool={} is_error={}",
                    tool_name, is_error
                );
            }
            _ => {
                println!("[test]   pre[{i}] Other: {:?}", std::mem::discriminant(msg));
            }
        }
    }
    let turn2_messages = session
        .get_agent()
        .prompt(PromptInput::Text("读取 test.txt 的内容，使用 read 工具"))
        .await
        .expect("turn 2 prompt failed");

    // Print turn 2 messages
    println!("[test] Turn 2 messages ({}):", turn2_messages.len());
    for (i, msg) in turn2_messages.iter().enumerate() {
        match msg {
            AgentMessage::Assistant { content, .. } => {
                for block in content.iter() {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            println!("[test]   [{i}] Assistant Text: {text}");
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => {
                            println!(
                                "[test]   [{i}] ToolCall: id={id} name={name} args={arguments}"
                            );
                        }
                        ContentBlock::Thinking { thinking, .. } => {
                            println!("[test]   [{i}] Thinking: {thinking}");
                        }
                        _ => {}
                    }
                }
            }
            AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                println!("[test]   [{i}] ToolResult: tool={tool_name} id={tool_call_id} is_error={is_error} text={text}");
            }
            AgentMessage::BashExecution {
                command,
                output,
                exit_code,
                ..
            } => {
                println!("[test]   [{i}] BashExecution: cmd={command} exit={exit_code:?} output={output}");
            }
            _ => {
                println!("[test]   [{i}] Other: {msg:?}");
            }
        }
    }

    // Verify turn 2 had a tool call (read tool, different from turn 1)
    let turn2_tool_calls: Vec<&AgentMessage> = turn2_messages
        .iter()
        .filter(|m| {
            matches!(m, AgentMessage::Assistant { content, .. } if content.iter().any(|b| matches!(b, ContentBlock::ToolCall { name, .. } if name == "read")))
        })
        .collect();
    assert!(
        !turn2_tool_calls.is_empty(),
        "Turn 2 should have a read tool call to read the file"
    );

    // Verify turn 2 had a tool result
    let turn2_tool_results: Vec<&AgentMessage> = turn2_messages
        .iter()
        .filter(|m| matches!(m, AgentMessage::ToolResult { .. }))
        .collect();
    assert!(
        !turn2_tool_results.is_empty(),
        "Turn 2 should have at least one tool result"
    );

    // Verify the final assistant response mentions "hello world" or the file content
    let final_text: String = turn2_messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Assistant { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");

    println!("[test] Final assistant text: {final_text}");
    assert!(
        final_text.to_lowercase().contains("hello world")
            || final_text.to_lowercase().contains("hello")
            || final_text.to_lowercase().contains("test.txt"),
        "Final response should mention the file content, got: {final_text}"
    );

    // ── Verify agent state has all messages ────────────────────────────
    let all_messages = session.get_agent().messages().await;
    println!(
        "[test] Total messages in agent state: {}",
        all_messages.len()
    );
    assert!(
        all_messages.len() >= 4,
        "Agent state should have at least 4 messages (2 user + 2 assistant), got {}",
        all_messages.len()
    );
    // ── Analyze persisted session ────────────────────────────────────────
    let session_path = tmp.path().join("test-session.jsonl");
    println!("[test] === Session file: {} ===", session_path.display());
    if session_path.exists() {
        let raw = std::fs::read_to_string(&session_path).expect("read session file");
        let file_lines: Vec<&str> = raw.lines().collect();
        println!("[test] Session file has {} lines", file_lines.len());

        // Parse header
        if let Some(header_line) = file_lines.first() {
            if let Ok(header) = serde_json::from_str::<serde_json::Value>(header_line) {
                println!("[test]   Header:");
                println!(
                    "[test]     type:      {}",
                    header.get("type").and_then(|v| v.as_str()).unwrap_or("?")
                );
                println!(
                    "[test]     version:   {}",
                    header
                        .get("version")
                        .and_then(|v| v.as_u64())
                        .map(|v| v.to_string())
                        .unwrap_or("?".to_string())
                );
                println!(
                    "[test]     id:        {}",
                    header.get("id").and_then(|v| v.as_str()).unwrap_or("?")
                );
                println!(
                    "[test]     timestamp: {}",
                    header
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                );
                println!(
                    "[test]     cwd:       {}",
                    header.get("cwd").and_then(|v| v.as_str()).unwrap_or("?")
                );
            }
        }

        // Parse entries — format: {"type":"message","id":"...","parentId":...,"timestamp":"...","message":{...}}
        // The "message" field contains the serialized AgentMessage with a "role" field.
        let mut user_count = 0u32;
        let mut assistant_count = 0u32;
        let mut tool_result_count = 0u32;
        let mut bash_count = 0u32;
        let mut read_count = 0u32;
        for line in file_lines.iter().skip(1) {
            if let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) {
                let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("?");
                if entry_type == "message" {
                    if let Some(msg) = entry.get("message") {
                        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("?");
                        match role {
                            "user" => user_count += 1,
                            "assistant" => {
                                assistant_count += 1;
                                // Check for tool calls inside content blocks
                                if let Some(content) = msg.get("content").and_then(|v| v.as_array())
                                {
                                    for block in content {
                                        if block.get("type").and_then(|v| v.as_str())
                                            == Some("toolCall")
                                        {
                                            if let Some(name) =
                                                block.get("name").and_then(|v| v.as_str())
                                            {
                                                match name {
                                                    "bash" => bash_count += 1,
                                                    "read" => read_count += 1,
                                                    _ => {}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            "tool" | "toolResult" => tool_result_count += 1,
                            _ => {
                                println!("[test]   Unknown role: {role}");
                            }
                        }
                    }
                } else {
                    println!("[test]   Non-message entry: type={entry_type}");
                }
            }
        }
        println!("[test]   Entries: user={user_count} assistant={assistant_count} tool_result={tool_result_count}");
        println!("[test]   Tool calls: bash={bash_count} read={read_count}");
        println!(
            "[test]   Total entries (excl. header): {}",
            file_lines.len() - 1
        );

        // Verify both tools were used
        assert!(
            bash_count >= 1,
            "Session should contain at least one bash tool call"
        );
        assert!(
            read_count >= 1,
            "Session should contain at least one read tool call"
        );
        assert!(
            user_count >= 2,
            "Session should contain at least 2 user messages"
        );
        assert!(
            assistant_count >= 2,
            "Session should contain at least 2 assistant messages"
        );
        println!("[test] === Session analysis complete ===");
    } else {
        println!(
            "[test] WARNING: session file not found at {}",
            session_path.display()
        );
    }
}

/// Regression test: `set_model` / `set_thinking_level` / `set_active_tools_by_name`
/// / `send_custom_message` must write through to the agent's **shared** state
/// (previously they mutated the `Agent::state()` snapshot clone, so the
/// changes were silently lost — see PORTING_MISTAKES.md).
#[tokio::test]
async fn test_state_mutations_persist_to_agent() {
    use pi_coding_agent::core::agent_session::CustomMessageOptions;
    use pi_coding_agent::core::model_registry::ProviderConfig;
    use std::collections::HashMap;

    // Thinking-capable model so set_thinking_level("high") is a real change.
    let mut model = make_model();
    model.reasoning = true;
    model.thinking_level_map = Some(HashMap::new());

    // 用临时目录隔离 agent_dir，避免测试污染 ~/.pi-rs/agent
    // （persist_session + set_model 会写 session 文件和 settings.json）。
    let tmp = tempfile::tempdir().expect("tempdir");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model),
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
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: false,
        extension_registry: None,
        cli_provider: None,
        cli_model: None,
        persist_session: true,
        session_file: None,
        fork_from: None,
        session_dir: None,
        auth_storage: None,
        model_registry: None,
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("create_agent_session failed");

    // ── set_model: register a keyed provider so the auth pre-check passes ──
    session
        .get_model_registry()
        .register_provider(
            "openrouter",
            ProviderConfig {
                name: None,
                base_url: Some("https://openrouter.ai/api/v1".to_string()),
                api_key: Some("test-key".to_string()),
                api: Some("openai-completions".to_string()),
                headers: None,
                auth_header: None,
                models: None,
            },
        )
        .expect("register openrouter provider");
    let mut new_model = make_model();
    new_model.reasoning = true;
    new_model.thinking_level_map = Some(HashMap::new());
    new_model.id = "new-model-id".to_string();
    new_model.name = "New Model".to_string();
    session
        .set_model(new_model, false)
        .await
        .expect("set_model should succeed with a keyed provider");
    assert_eq!(
        session.get_model().await.id,
        "new-model-id",
        "set_model must update the agent's shared model state"
    );

    // ── set_thinking_level ──
    session.set_thinking_level("high", false).await;
    assert_eq!(
        session.get_thinking_level().await,
        "high",
        "set_thinking_level must update the agent's shared thinking level"
    );

    // ── set_active_tools_by_name ──
    session
        .set_active_tools_by_name(&["read".to_string()])
        .await;
    let active = session.get_active_tool_names().await;
    assert_eq!(active, vec!["read"], "active tools must reflect the change");

    // ── send_custom_message (triggerTurn=false appends to messages) ──
    session
        .send_custom_message(
            "test-type",
            "custom payload text",
            Some(CustomMessageOptions {
                trigger_turn: false,
                deliver_as: None,
            }),
        )
        .await;
    let messages = session.get_agent().messages().await;
    let found = messages.iter().any(|m| {
        matches!(m, pi_agent_core::types::AgentMessage::User { content, .. } if content.iter().any(|c| {
            matches!(c, ContentBlock::Text { text, .. } if text == "custom payload text")
        }))
    });
    assert!(
        found,
        "custom message must be appended to the agent's messages"
    );
}

/// Regression test: `prompt()` must propagate the "no API key" error instead
/// of silently returning (TS `prompt()` throws `formatNoApiKeyFoundMessage`).
/// Without this, ACP/RPC clients only see the misleading "agent run failed to
/// start or completed without AgentEnd" and never learn the real cause.
///
/// TS-aligned auth semantics (`model-registry.ts` `getApiKeyAndHeaders`): an
/// unknown provider passes the check (local-endpoint assumption); only a
/// provider declaring `authHeader: true` without a key fails. We register the
/// fake provider with `authHeader: true` and no key to exercise the error path.
#[tokio::test]
async fn test_prompt_returns_error_when_no_api_key() {
    // A model whose provider requires an Authorization header but has no key
    // in env / auth.json / models.json / registered providers.
    let mut model = make_model();
    model.provider = "zzz-no-api-key-provider".to_string();
    model.id = "zzz-no-api-key-model".to_string();

    let registry = ModelRegistry::new(vec![]);
    registry
        .register_provider(
            "zzz-no-api-key-provider",
            ProviderConfig {
                name: None,
                base_url: None,
                api_key: None,
                api: None,
                headers: None,
                auth_header: Some(true),
                models: None,
            },
        )
        .expect("register provider");

    let tmp = tempfile::tempdir().expect("tempdir");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: ".".to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model),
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
        custom_tools: None,
        tools_options: None,
        extension_flags: None,
        extension_paths: Vec::new(),
        enable_extensions: false,
        extension_registry: None,
        cli_provider: None,
        cli_model: None,
        persist_session: true,
        session_file: None,
        fork_from: None,
        session_dir: Some(tmp.path().to_string_lossy().to_string()),
        auth_storage: None,
        model_registry: Some(registry),
        resource_loader: None,
        session_manager: None,
        settings_manager: None,
        session_start_event: None,
        ui_context: None,
        trust_override: None,
        default_project_trust: None,
    })
    .await
    .expect("session creation must succeed");

    let err = session
        .prompt("hello", None)
        .await
        .expect_err("prompt must fail when the model's provider has no API key");
    assert!(
        err.contains("No API key found for zzz-no-api-key-provider"),
        "error must name the provider, got: {err}"
    );
}

/// `--default-trust` (CLI) must reach the trust resolution used for
/// `ctx.isProjectTrusted()`: `Some(Always)` trusts a project that would
/// otherwise be "ask + no UI → false", `None` falls back to the settings value.
#[tokio::test]
async fn test_default_project_trust_override_reaches_extension_context() {
    use pi_coding_agent::core::project_trust::DefaultProjectTrust;

    let project = tempfile::tempdir().expect("tempdir");
    // A trust-requiring project resource makes the "ask" policy matter.
    std::fs::create_dir_all(project.path().join(".pi-rs").join("skills")).expect("skills dir");
    let agent_dir = tempfile::tempdir().expect("tempdir");

    let build = |cwd: String, agent_dir: String, policy: Option<DefaultProjectTrust>| {
        CreateAgentSessionOptions {
            cwd,
            agent_dir: Some(agent_dir),
            model: Some(make_model()),
            thinking_level: None,
            scoped_models: None,
            no_tools: Some(pi_coding_agent::core::sdk::NoToolsMode::All),
            tools: None,
            exclude_tools: None,
            custom_prompt: None,
            append_system_prompt: None,
            session_name: None,
            stream_fn: None,
            convert_to_llm: None,
            custom_tools: None,
            tools_options: None,
            extension_flags: None,
            extension_paths: Vec::new(),
            enable_extensions: false,
            extension_registry: None,
            cli_provider: None,
            cli_model: None,
            persist_session: false,
            session_file: None,
            fork_from: None,
            session_dir: None,
            auth_storage: None,
            model_registry: None,
            resource_loader: None,
            session_manager: None,
            settings_manager: None,
            session_start_event: None,
            ui_context: None,
            trust_override: None,
            default_project_trust: policy,
        }
    };

    let (session, _result) = create_agent_session(build(
        project.path().to_string_lossy().to_string(),
        agent_dir.path().to_string_lossy().to_string(),
        Some(DefaultProjectTrust::Always),
    ))
    .await
    .expect("create_agent_session failed");
    assert!(
        session.get_extension_context().is_project_trusted,
        "--default-trust always should trust the project"
    );

    // With no flag and no `defaultProjectTrust` in settings, pi-rs defaults to
    // always trusting the project.
    let (session, _result) = create_agent_session(build(
        project.path().to_string_lossy().to_string(),
        agent_dir.path().to_string_lossy().to_string(),
        None,
    ))
    .await
    .expect("create_agent_session failed");
    assert!(
        session.get_extension_context().is_project_trusted,
        "the pi-rs default trust policy is always"
    );

    // An explicit ask setting is honored and, without UI, stays untrusted.
    std::fs::write(
        agent_dir.path().join("settings.json"),
        r#"{"defaultProjectTrust":"ask"}"#,
    )
    .expect("write settings");
    let (session, _result) = create_agent_session(build(
        project.path().to_string_lossy().to_string(),
        agent_dir.path().to_string_lossy().to_string(),
        None,
    ))
    .await
    .expect("create_agent_session failed");
    assert!(
        !session.get_extension_context().is_project_trusted,
        "settings.json ask + no UI should stay untrusted"
    );

    // The store must follow the same custom agent_dir as settings. A stored
    // false decision outranks the `always` policy.
    let trust_store = pi_coding_agent::core::trust_manager::ProjectTrustStore::new(
        agent_dir.path().to_str().expect("agent dir"),
    );
    trust_store.set(project.path().to_str().expect("project dir"), Some(false));
    let (session, _result) = create_agent_session(build(
        project.path().to_string_lossy().to_string(),
        agent_dir.path().to_string_lossy().to_string(),
        Some(DefaultProjectTrust::Always),
    ))
    .await
    .expect("create_agent_session failed");
    assert!(
        !session.get_extension_context().is_project_trusted,
        "stored decision must be read from the caller-supplied agent_dir"
    );
}

/// `create_agent_session_from_services` must keep the settings manager it was
/// given; otherwise `default_project_trust: None` silently falls back to a
/// fresh on-disk manager instead of the services' settings.
#[tokio::test]
async fn test_services_settings_manager_drives_trust_fallback() {
    use pi_coding_agent::core::agent_session_services::{
        create_agent_session_from_services, create_agent_session_services,
        CreateAgentSessionFromServicesOptions, CreateAgentSessionServicesOptions,
    };
    use pi_coding_agent::core::sdk::NoToolsMode;
    use pi_coding_agent::core::session_manager::SessionManager;
    use pi_coding_agent::core::settings_manager::{
        DefaultProjectTrust as SettingsTrust, InMemorySettingsStorage, Settings, SettingsManager,
    };

    let project = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(project.path().join(".pi-rs").join("skills")).expect("skills dir");
    let agent_dir = tempfile::tempdir().expect("tempdir");

    let settings_manager = SettingsManager::new(
        Box::new(InMemorySettingsStorage::new()),
        Settings {
            default_project_trust: Some(SettingsTrust::Always),
            ..Settings::default()
        },
        Settings::default(),
    );
    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: project.path().to_string_lossy().to_string(),
        agent_dir: Some(agent_dir.path().to_string_lossy().to_string()),
        auth_storage: None,
        settings_manager: Some(settings_manager),
        model_registry: Some(ModelRegistry::new(vec![make_model()])),
        resource_loader_options: None,
    })
    .await;
    let session_manager = SessionManager::new(
        &project.path().to_string_lossy(),
        &agent_dir.path().to_string_lossy(),
        None,
        false,
        None,
    );

    let (session, _services, _result) =
        create_agent_session_from_services(CreateAgentSessionFromServicesOptions {
            services,
            session_manager,
            model: Some(make_model()),
            thinking_level: None,
            scoped_models: None,
            tools: None,
            no_tools: Some(NoToolsMode::All),
            exclude_tools: None,
            custom_tools: None,
            tools_options: None,
            extension_registry: None,
            fallback_message: None,
            session_start_event: None,
            ui_context: None,
            trust_override: None,
            default_project_trust: None,
        })
        .await
        .expect("create_agent_session_from_services failed");

    assert!(
        session.get_extension_context().is_project_trusted,
        "the services' `always` setting must be used when no CLI override is present"
    );
}

/// 下游（pi-rs-gui 等）把这些 session 调用放进 `tokio::spawn`，future 必须
/// 保持 `Send`。v1.87.22 的 `get_context_usage` 把 `MutexGuard` 留在提前
/// `return` 的作用域里、后面还有 `.await`，future 变成 `!Send`，下游编译失败。
/// 这里只做编译期断言，不实际执行任何调用。
#[allow(dead_code)]
fn assert_session_futures_send(session: &pi_coding_agent::core::agent_session::AgentSession) {
    fn assert_send<T: Send>(_: T) {}

    assert_send(session.get_context_usage());
    assert_send(session.get_messages());
    assert_send(session.get_model());
    assert_send(session.get_thinking_level());
    assert_send(session.is_streaming());
    assert_send(session.prompt("hello", None));
    assert_send(session.abort());
    assert_send(session.compact(None));
    assert_send(session.set_thinking_level("high", false));
    assert_send(session.set_model(make_model(), false));
    assert_send(session.cycle_model("forward"));
    assert_send(session.reload());
    assert_send(session.session_mgr_switch("unused.jsonl", None));
    assert_send(session.set_steering_mode(pi_agent_core::types::QueueMode::All));
    assert_send(session.set_follow_up_mode(pi_agent_core::types::QueueMode::All));
    assert_send(session.dispose_inner());
}
