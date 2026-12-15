#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::field_reassign_with_default
)]

//! TUI end-to-end tests over a pseudo-terminal (no real TTY required).
//!
//! Architecture (fork mode, same pattern as grok-build's pty harness):
//!
//! - The test binary re-executes itself with `PI_TUI_E2E_CHILD=1` and
//!   `--exact child_process_runner`; the child builds an `AgentSession` with
//!   a **mock stream_fn** (no network, no API key) and runs the interactive
//!   TUI against the PTY slave.
//! - The parent opens a `portable-pty` pair, drives the TUI by writing keys
//!   to the master (Enter/Ctrl+C/Esc) and asserts on the rendered
//!   output streamed back from the master reader.
//!
//! Coverage: launch + prompt render, chat flow with streamed mock reply,
//! Ctrl+C abort of a long stream, clean quit paths (double Ctrl+C) and
//! exit code 0 with terminal restored.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_agent_core::pi_ai_types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, StopReason, StreamResponse, Usage,
};
use pi_agent_core::types::{StreamFn, StreamFnOptions};
use pi_coding_agent::core::model_registry::ModelRegistry;
use pi_coding_agent::core::sdk::{create_agent_session, CreateAgentSessionOptions};
use pi_extension_api::hook::{CommandRegistration, CommandRegistry, HookHandler};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

const CHILD_ENV: &str = "PI_TUI_E2E_CHILD";
const TOOLS2_ENV: &str = "PI_TUI_E2E_TWO_TOOLS";
const LONG_ENV: &str = "PI_TUI_E2E_LONG_STREAM";
const BIG_ENV: &str = "PI_TUI_E2E_BIG_STREAM";
/// Queue-stream mock: round 1 streams slowly (follow-up queueing window);
/// rounds 2+ answer instantly with the round number in the reply.
const QUEUE_ENV: &str = "PI_TUI_E2E_QUEUE_STREAM";
/// Retry mock: first stream call fails with a retryable 503; later calls
/// answer instantly (provider-retry display + Esc aborts the backoff).
const RETRY_ENV: &str = "PI_TUI_E2E_RETRY_STREAM";
/// Retry-abort mock: first call fails with 503; the retried call streams one
/// chunk and waits for the abort signal so the TUI can exercise
/// `Aborted after N retry attempt(s)`.
const RETRY_ABORT_ENV: &str = "PI_TUI_E2E_RETRY_ABORT_STREAM";
/// Restored-session mock: the child opens this session file so the TUI must
/// render its persisted history on startup (TS `rebuildChatFromMessages`).
const RESUME_ENV: &str = "PI_TUI_E2E_RESUME_FILE";
/// Persist the mock session so the quit-path resume hint has a file to point
/// at (TS `formatResumeCommand` returns `None` without a written session file).
const PERSIST_ENV: &str = "PI_TUI_E2E_PERSIST_SESSION";
/// 扩展自定义渲染 E2E：注册一个带 `render` 的工具，mock 模型调用它。
const CUSTOM_TOOL_ENV: &str = "PI_TUI_E2E_CUSTOM_TOOL";
/// 扩展工具中止 E2E：工具阻塞到 `invocation.abort` 触发。
const SLOW_TOOL_ENV: &str = "PI_TUI_E2E_SLOW_TOOL";
const REAL_ENV: &str = "PI_E2E_REAL_OLLAMA";
const OLLAMA_MODEL: &str = "deepseek-v4-flash:0731";
const MOCK_REPLY: &str = "Hello from the mock LLM!";
const WIDTH: u16 = 100;
const HEIGHT: u16 = 30;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Budget for a real LLM round-trip (network + generation).
const REAL_TIMEOUT: Duration = Duration::from_secs(90);

// ────────────────────────────────────────────────────────────────────────────
// Mock LLM
// ────────────────────────────────────────────────────────────────────────────

fn mock_model() -> pi_agent_core::pi_ai_types::Model {
    pi_agent_core::pi_ai_types::Model {
        input_limits: None,
        prompt_cache: None,
        id: "mock-model".into(),
        name: "Mock Model".into(),
        api: "mock-api".into(),
        provider: "mock".into(),
        base_url: "http://mock.local".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: pi_agent_core::pi_ai_types::ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: vec![],
        },
        context_window: 128_000,
        max_tokens: 4096,
        sampling_params: None,
        headers: None,
        compat: None,
    }
}

fn partial_msg(text: &str) -> AssistantMessage {
    AssistantMessage {
        provider_thinking_level: None,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            text_signature: None,
        }],
        api: "mock-api".into(),
        provider: "mock".into(),
        model: "mock-model".into(),
        response_model: None,
        response_id: Some("mock-response-1".into()),
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
        deferred: None,
    }
}

/// Build the mock LLM stream.
///
/// Short mode: a fixed set of deltas then completion (used by the chat-flow
/// test). Long mode: keeps emitting deltas every 80 ms until the abort signal
/// fires, then finishes with `Stop` (used by the Ctrl+C test).
fn mock_stream_fn(long: bool) -> StreamFn {
    Arc::new(
        move |_model, _context, _thinking, options: StreamFnOptions| {
            Box::pin(async move {
                let signal = options.signal;
                let stream: StreamResponse = if long {
                    // Round 1 emits TextStart (agent_loop only forwards deltas
                    // once a Start was seen); subsequent rounds emit a delta
                    // every 200 ms until the abort signal fires, then Done.
                    let started = false;
                    Box::new(futures::stream::unfold(
                        (started, String::new(), signal),
                        |(mut started, mut text, signal)| {
                            Box::pin(async move {
                                if let Some(rx) = signal.as_ref() {
                                    if *rx.borrow() {
                                        let mut final_msg = partial_msg(&text);
                                        final_msg.stop_reason = StopReason::Aborted;
                                        return Some((
                                            AssistantMessageEvent::Done {
                                                reason: StopReason::Aborted,
                                                message: final_msg,
                                            },
                                            (started, text, signal),
                                        ));
                                    }
                                }
                                let ev = if !started {
                                    started = true;
                                    AssistantMessageEvent::Start {
                                        partial: std::sync::Arc::new(partial_msg("")),
                                    }
                                } else {
                                    text.push_str("chunk ");
                                    AssistantMessageEvent::TextDelta {
                                        content_index: 0,
                                        delta: "chunk ".to_string(),
                                        partial: std::sync::Arc::new(partial_msg(&text)),
                                    }
                                };
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                Some((ev, (started, text, signal)))
                            })
                        },
                    ))
                } else {
                    let mut text = String::new();
                    let mut events = vec![AssistantMessageEvent::Start {
                        partial: std::sync::Arc::new(partial_msg("")),
                    }];
                    for word in MOCK_REPLY.split(' ') {
                        text.push_str(word);
                        text.push(' ');
                        events.push(AssistantMessageEvent::TextDelta {
                            content_index: 0,
                            delta: format!("{word} "),
                            partial: std::sync::Arc::new(partial_msg(text.trim_end())),
                        });
                    }
                    events.push(AssistantMessageEvent::TextEnd {
                        content_index: 0,
                        content: MOCK_REPLY.to_string(),
                        partial: std::sync::Arc::new(partial_msg(MOCK_REPLY)),
                    });
                    let mut final_msg = partial_msg(MOCK_REPLY);
                    final_msg.stop_reason = StopReason::Stop;
                    events.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: final_msg,
                    });
                    Box::new(futures::stream::iter(events))
                };
                Ok(stream as StreamResponse)
            })
        },
    )
}

/// Big-stream mock: one reply that grows to ~80 chunks (mixed CJK/ASCII,
/// a few ms apart so the TUI re-wraps the growing message across many
/// frames), then completes on its own. Used to exercise the streaming
/// churn without an abort.
fn mock_big_stream_fn() -> StreamFn {
    Arc::new(
        move |_model, _context, _thinking, _options: StreamFnOptions| {
            Box::pin(async move {
                let mut text = String::new();
                let mut events = vec![AssistantMessageEvent::Start {
                    partial: std::sync::Arc::new(partial_msg("")),
                }];
                for i in 0..80 {
                    let delta = format!("第{i}段数据：这是混排的中文与英文 padding padding padding padding 让行在终端宽度下换行。\n");
                    text.push_str(&delta);
                    events.push(AssistantMessageEvent::TextDelta {
                        content_index: 0,
                        delta,
                        partial: std::sync::Arc::new(partial_msg(&text)),
                    });
                }
                events.push(AssistantMessageEvent::TextEnd {
                    content_index: 0,
                    content: text.clone(),
                    partial: std::sync::Arc::new(partial_msg(&text)),
                });
                let mut final_msg = partial_msg(&text);
                final_msg.stop_reason = StopReason::Stop;
                events.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: final_msg,
                });
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(Box::new(futures::stream::iter(events)) as StreamResponse)
            })
        },
    )
}

/// Queue-stream mock: round 1 streams 15 deltas at 150 ms (a window for
/// the parent to queue follow-ups mid-run); rounds 2+ answer instantly.
/// The reply text encodes the round number so the parent can tell turns
/// apart ("Reply number 1" = first run, etc.).
fn queue_mock_stream_fn() -> StreamFn {
    let round = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Arc::new(
        move |_model, _context, _thinking, _options: StreamFnOptions| {
            let round = round.clone();
            Box::pin(async move {
                let n = round.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if n == 1 {
                    let stream = futures::stream::unfold(
                        (false, String::new(), 0u32, false),
                        move |(mut started, mut text, mut i, mut done)| {
                            Box::pin(async move {
                                if done {
                                    return None;
                                }
                                let ev = if i >= 15 {
                                    done = true;
                                    let mut final_msg = partial_msg(&text);
                                    final_msg.stop_reason = StopReason::Stop;
                                    AssistantMessageEvent::Done {
                                        reason: StopReason::Stop,
                                        message: final_msg,
                                    }
                                } else if !started {
                                    started = true;
                                    AssistantMessageEvent::Start {
                                        partial: std::sync::Arc::new(partial_msg("")),
                                    }
                                } else {
                                    i += 1;
                                    text.push_str("slow ");
                                    AssistantMessageEvent::TextDelta {
                                        content_index: 0,
                                        delta: "slow ".to_string(),
                                        partial: std::sync::Arc::new(partial_msg(&text)),
                                    }
                                };
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                Some((ev, (started, text, i, done)))
                            })
                        },
                    );
                    Ok(Box::new(stream) as StreamResponse)
                } else {
                    let reply = format!("Reply number {n}");
                    let mut final_msg = partial_msg(&reply);
                    final_msg.stop_reason = StopReason::Stop;
                    let events = vec![
                        AssistantMessageEvent::Start {
                            partial: std::sync::Arc::new(partial_msg("")),
                        },
                        AssistantMessageEvent::TextEnd {
                            content_index: 0,
                            content: reply.clone(),
                            partial: std::sync::Arc::new(partial_msg(&reply)),
                        },
                        AssistantMessageEvent::Done {
                            reason: StopReason::Stop,
                            message: final_msg,
                        },
                    ];
                    Ok(Box::new(futures::stream::iter(events)) as StreamResponse)
                }
            })
        },
    )
}

/// Retry mock: stream call 1 fails with a retryable provider error (503),
/// later calls succeed instantly with `Reply number {n}`. Exercises the
/// auto-retry countdown display and Esc-abort (TS RetryStatusIndicator).
fn retry_mock_stream_fn() -> StreamFn {
    let round = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Arc::new(
        move |_model, _context, _thinking, _options: StreamFnOptions| {
            let round = round.clone();
            Box::pin(async move {
                let n = round.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if n == 1 {
                    return Err("provider returned error: 503 service unavailable".into());
                }
                let reply = format!("Reply number {n}");
                let mut final_msg = partial_msg(&reply);
                final_msg.stop_reason = StopReason::Stop;
                let events = vec![
                    AssistantMessageEvent::Start {
                        partial: std::sync::Arc::new(partial_msg("")),
                    },
                    AssistantMessageEvent::TextEnd {
                        content_index: 0,
                        content: reply.clone(),
                        partial: std::sync::Arc::new(partial_msg(&reply)),
                    },
                    AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: final_msg,
                    },
                ];
                Ok(Box::new(futures::stream::iter(events)) as StreamResponse)
            })
        },
    )
}

/// Retry-abort mock: first call fails with a retryable 503; the second call
/// emits one text delta and then waits for the abort signal, allowing the TUI
/// to show the retry-attempt-aware abort wording.
fn retry_abort_mock_stream_fn() -> StreamFn {
    let round = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Arc::new(
        move |_model, _context, _thinking, options: StreamFnOptions| {
            let round = round.clone();
            let signal = options.signal;
            Box::pin(async move {
                let n = round.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if n == 1 {
                    return Err("provider returned error: 503 service unavailable".into());
                }
                let stream = futures::stream::unfold(
                    (0u8, String::new(), signal),
                    |(step, mut text, signal)| {
                        Box::pin(async move {
                            if let Some(rx) = signal.as_ref() {
                                if *rx.borrow() {
                                    let mut partial = partial_msg(&text);
                                    partial.stop_reason = StopReason::Aborted;
                                    partial.error_message = Some("Request was aborted".into());
                                    return Some((
                                        AssistantMessageEvent::Error {
                                            reason: StopReason::Aborted,
                                            error: partial,
                                        },
                                        (3, text, signal),
                                    ));
                                }
                            }
                            let event = match step {
                                0 => AssistantMessageEvent::Start {
                                    partial: std::sync::Arc::new(partial_msg("")),
                                },
                                1 => {
                                    text.push_str("retry-stream");
                                    AssistantMessageEvent::TextDelta {
                                        content_index: 0,
                                        delta: "retry-stream".into(),
                                        partial: std::sync::Arc::new(partial_msg(&text)),
                                    }
                                }
                                _ => {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    return Some((
                                        AssistantMessageEvent::ThinkingDelta {
                                            content_index: 0,
                                            delta: String::new(),
                                            partial: std::sync::Arc::new(partial_msg(&text)),
                                        },
                                        (2, text, signal),
                                    ));
                                }
                            };
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Some((event, (step + 1, text, signal)))
                        })
                    },
                );
                Ok(Box::new(stream) as StreamResponse)
            })
        },
    )
}

/// Create an AgentSession wired to the mock LLM.
async fn create_mock_session() -> pi_coding_agent::core::agent_session::AgentSession {
    let mut opts = CreateAgentSessionOptions::default();
    opts.cwd = std::env::temp_dir().display().to_string();
    opts.agent_dir = Some(std::env::temp_dir().display().to_string());
    opts.stream_fn = Some(if std::env::var(SLOW_TOOL_ENV).is_ok() {
        slow_tool_stream_fn()
    } else if std::env::var(CUSTOM_TOOL_ENV).is_ok() {
        custom_tool_stream_fn()
    } else if std::env::var(BIG_ENV).is_ok() {
        mock_big_stream_fn()
    } else if std::env::var(QUEUE_ENV).is_ok() {
        queue_mock_stream_fn()
    } else if std::env::var(RETRY_ENV).is_ok() {
        retry_mock_stream_fn()
    } else if std::env::var(RETRY_ABORT_ENV).is_ok() {
        retry_abort_mock_stream_fn()
    } else {
        mock_stream_fn(std::env::var(LONG_ENV).is_ok())
    });
    opts.cli_provider = Some("mock".into());
    opts.cli_model = Some("mock-model".into());
    opts.enable_extensions = false;
    // Restored-session path: open an existing session file so the TUI has
    // persisted history to render on startup.
    if let Ok(path) = std::env::var(RESUME_ENV) {
        opts.session_file = Some(path);
        opts.persist_session = true;
    }
    // Resume-hint e2e：需要会话真正落盘。
    if std::env::var(PERSIST_ENV).is_ok() {
        opts.persist_session = true;
    }
    opts.model_registry = Some(ModelRegistry::new(vec![mock_model()]));
    let mut registry = pi_extension_api::ExtensionRegistry::new();
    registry.register(
        Box::new(TestCmdHandler),
        pi_extension_api::create_builtin_source_info("test-ext"),
    );
    if std::env::var(CUSTOM_TOOL_ENV).is_ok() || std::env::var(SLOW_TOOL_ENV).is_ok() {
        registry.register(
            Box::new(CustomRenderToolExt),
            pi_extension_api::create_builtin_source_info("custom-render-ext"),
        );
    }
    // 扩展命令起 run 的 E2E（/runprompt）由 TestCmdHandler 提供。
    opts.extension_registry = Some(registry);
    let (session, _result) = create_agent_session(opts).await.expect("mock session");
    session
}

/// Mock LLM that requests TWO `bash` tool calls (same tool name!) on the
/// first two turns, then finishes with plain text. The bash tool is the
/// real one, so it streams `ToolExecutionUpdate` snapshots of the output
/// while running — this drives the tool-output streaming path AND the
/// per-call-id state isolation for same-name tools.
fn mock_two_bash_tools_stream_fn() -> StreamFn {
    Arc::new(move |_model, context, _thinking, _opts: StreamFnOptions| {
        let tool_results = context
            .messages
            .iter()
            .filter(|m| matches!(m, pi_agent_core::pi_ai_types::Message::ToolResult { .. }))
            .count();
        Box::pin(async move {
            let (msg, reason) = match tool_results {
                0 => (
                    AssistantMessage {
                        provider_thinking_level: None,
                        content: vec![ContentBlock::ToolCall {
                            id: "bash-1".into(),
                            name: "bash".into(),
                            arguments: serde_json::json!({"command": "echo hello-one"}),
                            thought_signature: None,
                            namespace: None,
                        }],
                        api: "mock-api".into(),
                        provider: "mock".into(),
                        model: "mock-model".into(),
                        response_model: None,
                        response_id: None,
                        diagnostics: None,
                        usage: Usage::default(),
                        stop_reason: StopReason::ToolUse,
                        error_message: None,
                        raw_stop_reason: None,
                        end_turn: None,
                        timestamp: 0,
                        deferred: None,
                    },
                    StopReason::ToolUse,
                ),
                1 => (
                    AssistantMessage {
                        provider_thinking_level: None,
                        content: vec![ContentBlock::ToolCall {
                            id: "bash-2".into(),
                            name: "bash".into(),
                            arguments: serde_json::json!({"command": "echo hello-two"}),
                            thought_signature: None,
                            namespace: None,
                        }],
                        api: "mock-api".into(),
                        provider: "mock".into(),
                        model: "mock-model".into(),
                        response_model: None,
                        response_id: None,
                        diagnostics: None,
                        usage: Usage::default(),
                        stop_reason: StopReason::ToolUse,
                        error_message: None,
                        raw_stop_reason: None,
                        end_turn: None,
                        timestamp: 0,
                        deferred: None,
                    },
                    StopReason::ToolUse,
                ),
                _ => {
                    let mut msg = partial_msg("All tools done.");
                    msg.stop_reason = StopReason::Stop;
                    (msg, StopReason::Stop)
                }
            };
            Ok(
                Box::new(futures::stream::iter(vec![AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                }])) as StreamResponse,
            )
        })
    })
}

/// AgentSession wired to the two-bash-tools mock.
async fn create_two_bash_tools_session() -> pi_coding_agent::core::agent_session::AgentSession {
    let mut opts = CreateAgentSessionOptions::default();
    opts.cwd = std::env::temp_dir().display().to_string();
    opts.agent_dir = Some(std::env::temp_dir().display().to_string());
    opts.stream_fn = Some(mock_two_bash_tools_stream_fn());
    opts.cli_provider = Some("mock".into());
    opts.cli_model = Some("mock-model".into());
    opts.enable_extensions = false;
    opts.model_registry = Some(ModelRegistry::new(vec![mock_model()]));
    let (session, _result) = create_agent_session(opts).await.expect("two-bash session");
    session
}

/// Mock extension registering slash commands. The handlers write to
/// well-known files so the E2E test can observe execution.
struct TestCmdHandler;

#[async_trait::async_trait]
impl HookHandler for TestCmdHandler {
    fn name(&self) -> &str {
        "test-ext"
    }

    fn register_commands(&self, reg: &mut CommandRegistry) {
        reg.register(
            "testcmd",
            CommandRegistration {
                description: "test extension command".into(),
                execute: std::sync::Arc::new(|args, _ctx| {
                    Box::pin(async move {
                        std::fs::write("/tmp/tui_ext_cmd.log", format!("ran: {args}"))
                            .expect("write ext log");
                    })
                }),
                get_argument_completions: None,
            },
        );
        // 命令执行同步入队 follow-up（扩展自动延续通道）：命令跑完必须由
        // settled 队列消费并起一轮 run。
        reg.register(
            "runprompt",
            CommandRegistration {
                description: "queue a follow-up prompt from an extension command".into(),
                execute: std::sync::Arc::new(|args, ctx| {
                    let ctx = ctx.cloned();
                    Box::pin(async move {
                        if let Some(ctx) = ctx.as_ref() {
                            let prompt = format!("extension prompt: {args}");
                            (ctx.runtime.queue_follow_up)(prompt);
                        }
                    })
                }),
                get_argument_completions: None,
            },
        );
        reg.register(
            "uitest",
            CommandRegistration {
                description: "exercise the extension UI bridge".into(),
                execute: std::sync::Arc::new(|_args, ctx| {
                    let ctx = ctx.cloned();
                    Box::pin(async move {
                        // Confirm dialog → user answer recorded.
                        if let Some(ctx) = ctx.as_ref() {
                            let ok = (ctx.ui.confirm)("Confirm?", &serde_json::json!({"k": "v"}));
                            std::fs::write("/tmp/tui_ui_confirm.log", format!("confirm={ok}"))
                                .expect("write confirm log");
                        }
                        // Select dialog → user choice recorded.
                        if let Some(ctx) = ctx.as_ref() {
                            let choice = (ctx.ui.select)(
                                "Pick one",
                                &["alpha".to_string(), "beta".to_string()],
                                None,
                            )
                            .await;
                            std::fs::write("/tmp/tui_ui_select.log", format!("select={choice:?}"))
                                .expect("write select log");
                        }
                    })
                }),
                get_argument_completions: None,
            },
        );
    }
}

/// Model pointing at Ollama Cloud's OpenAI-compatible endpoint. The API key
/// is provided via `OPENAI_API_KEY` in the child env (mapped from
/// `OLLAMA_API_KEY` by the parent test — pi-ai has no `ollama` provider key).
fn ollama_model() -> pi_agent_core::pi_ai_types::Model {
    pi_agent_core::pi_ai_types::Model {
        input_limits: None,
        prompt_cache: None,
        id: OLLAMA_MODEL.into(),
        name: "Ollama Cloud (deepseek-v4-flash)".into(),
        api: "openai-completions".into(),
        provider: "openai".into(),
        base_url: "https://ollama.com/v1".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: pi_agent_core::pi_ai_types::ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: vec![],
        },
        context_window: 128_000,
        max_tokens: 4096,
        sampling_params: None,
        headers: None,
        compat: None,
    }
}

/// AgentSession wired to the *real* provider stack (default stream_fn +
/// Ollama Cloud model). Network + API key required.
async fn create_real_session() -> pi_coding_agent::core::agent_session::AgentSession {
    let mut opts = CreateAgentSessionOptions::default();
    opts.cwd = std::env::temp_dir().display().to_string();
    opts.agent_dir = Some(std::env::temp_dir().display().to_string());
    opts.stream_fn = Some(pi_coding_agent::core::sdk::create_default_stream_fn(false));
    opts.cli_provider = Some("openai".into());
    opts.cli_model = Some(OLLAMA_MODEL.into());
    opts.enable_extensions = false;
    opts.model_registry = Some(ModelRegistry::new(vec![ollama_model()]));
    let (session, _result) = create_agent_session(opts).await.expect("real session");
    session
}

// ────────────────────────────────────────────────────────────────────────────
// Child process runner (spawned by the parent test with the PTY attached)
// ────────────────────────────────────────────────────────────────────────────

/// 带自定义渲染的扩展工具（E2E：验证 `renderCall`/`renderResult` +
/// `onUpdate` + `details` 的全链路）。
struct CustomRenderToolExt;

#[async_trait::async_trait]
impl HookHandler for CustomRenderToolExt {
    fn name(&self) -> &str {
        "custom-render-ext"
    }

    fn register_tools(&self, tools: &mut pi_extension_api::ToolRegistry) {
        tools.register(
            "custom_demo",
            pi_extension_api::ToolDefinition {
                name: "custom_demo".into(),
                label: Some("Custom Demo".into()),
                description: "demo tool with custom rendering".into(),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                })),
                render: Some(std::sync::Arc::new(
                    |ctx: &pi_extension_api::ToolRenderContext| {
                        use pi_extension_api::{
                            ToolRenderBlock as Block, ToolRenderOutput, ToolRenderSpan as Span,
                            ToolTextStyle as Style,
                        };
                        // 展开态与折叠态给不同标题，父侧测试据此断言 expanded 透传。
                        let state = if ctx.expanded {
                            "EXPANDED"
                        } else {
                            "COLLAPSED"
                        };
                        Some(ToolRenderOutput {
                            title: vec![
                                Span::new(Style::Success, "✓"),
                                Span::new(Style::Bold, " subagent "),
                                Span::new(Style::Accent, state.to_string()),
                            ],
                            blocks: vec![
                                Block::styled(Style::Muted, "CUSTOM-SUB"),
                                Block::styled(
                                    Style::Default,
                                    format!("CUSTOM-BODY {}", ctx.output.trim()),
                                ),
                                Block::styled(Style::Dim, "CUSTOM-FOOTER"),
                            ],
                        })
                    },
                )),
                ..Default::default()
            },
        );
        tools.register(
            "custom_slow",
            pi_extension_api::ToolDefinition {
                name: "custom_slow".into(),
                label: Some("Custom Slow".into()),
                description: "blocks until aborted".into(),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": {},
                })),
                ..Default::default()
            },
        );
    }

    async fn handle_tool_call(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        _ctx: &pi_extension_api::ExtensionContext,
        invocation: &pi_extension_api::ToolInvocation,
    ) -> Option<pi_extension_api::ToolCallOutput> {
        if tool_name == "custom_slow" {
            // 阻塞到中止信号（E2E：验证 signal 透传到扩展工具）。
            let mut invocation = invocation.clone();
            pi_extension_api::wait_aborted(&mut invocation.abort).await;
            return Some(pi_extension_api::ToolCallOutput {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "SLOW-ABORTED",
                })],
                details: None,
                is_error: true,
                terminate: None,
            });
        }
        if tool_name != "custom_demo" {
            return None;
        }
        // 先报一条中间结果（TS `onUpdate`），再返回终稿 + details。
        invocation.update(&pi_extension_api::ToolCallOutput {
            content: vec![serde_json::json!({ "type": "text", "text": "PARTIAL" })],
            details: Some(serde_json::json!({ "phase": "running" })),
            is_error: false,
            terminate: None,
        });
        let query = params
            .get("query")
            .and_then(|q| q.as_str())
            .unwrap_or_default();
        Some(pi_extension_api::ToolCallOutput {
            content: vec![serde_json::json!({
                "type": "text",
                "text": format!("FINAL {query}"),
            })],
            details: Some(serde_json::json!({ "phase": "done" })),
            is_error: false,
            terminate: None,
        })
    }
}

/// Mock LLM：第一轮请求 `custom_slow`（阻塞到中止），之后收尾。
fn slow_tool_stream_fn() -> StreamFn {
    Arc::new(move |_model, context, _thinking, _opts: StreamFnOptions| {
        let tool_results = context
            .messages
            .iter()
            .filter(|m| matches!(m, pi_agent_core::pi_ai_types::Message::ToolResult { .. }))
            .count();
        Box::pin(async move {
            let (content, reason) = if tool_results == 0 {
                (
                    vec![ContentBlock::ToolCall {
                        id: "slow-1".into(),
                        name: "custom_slow".into(),
                        arguments: serde_json::json!({}),
                        thought_signature: None,
                        namespace: None,
                    }],
                    StopReason::ToolUse,
                )
            } else {
                (
                    vec![ContentBlock::Text {
                        text: "after abort".into(),
                        text_signature: None,
                    }],
                    StopReason::Stop,
                )
            };
            let mut message = partial_msg("");
            message.content = content;
            message.stop_reason = reason.clone();
            let events = vec![
                AssistantMessageEvent::Start {
                    partial: std::sync::Arc::new(partial_msg("")),
                },
                AssistantMessageEvent::Done { reason, message },
            ];
            Ok(Box::new(futures::stream::iter(events)) as StreamResponse)
        })
    })
}

/// Mock LLM：第一轮请求 `custom_demo`，第二轮用普通文本收尾。
fn custom_tool_stream_fn() -> StreamFn {
    Arc::new(move |_model, context, _thinking, _opts: StreamFnOptions| {
        let tool_results = context
            .messages
            .iter()
            .filter(|m| matches!(m, pi_agent_core::pi_ai_types::Message::ToolResult { .. }))
            .count();
        Box::pin(async move {
            let (content, reason) = if tool_results == 0 {
                (
                    vec![ContentBlock::ToolCall {
                        id: "custom-1".into(),
                        name: "custom_demo".into(),
                        arguments: serde_json::json!({ "query": "hello" }),
                        thought_signature: None,
                        namespace: None,
                    }],
                    StopReason::ToolUse,
                )
            } else {
                (
                    vec![ContentBlock::Text {
                        text: "custom tool done".into(),
                        text_signature: None,
                    }],
                    StopReason::Stop,
                )
            };
            let mut message = partial_msg("");
            message.content = content;
            message.stop_reason = reason.clone();
            let events = vec![
                AssistantMessageEvent::Start {
                    partial: std::sync::Arc::new(partial_msg("")),
                },
                AssistantMessageEvent::Done { reason, message },
            ];
            Ok(Box::new(futures::stream::iter(events)) as StreamResponse)
        })
    })
}

#[test]
fn child_process_runner() {
    if std::env::var(CHILD_ENV).is_err() {
        return; // runs only when spawned by the e2e tests
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let code = runtime.block_on(async {
        let session = if std::env::var(REAL_ENV).is_ok() {
            create_real_session().await
        } else if std::env::var(TOOLS2_ENV).is_ok() {
            create_two_bash_tools_session().await
        } else {
            create_mock_session().await
        };
        pi_coding_agent::modes::interactive::run_interactive_mode(session).await
    });
    std::process::exit(code);
}

// ────────────────────────────────────────────────────────────────────────────
// PTY driver (parent side)
// ────────────────────────────────────────────────────────────────────────────

struct Tui {
    writer: Box<dyn std::io::Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    output: Vec<u8>,
}

impl Tui {
    fn spawn(long_stream: bool) -> Self {
        Self::spawn_inner(long_stream, None)
    }

    /// Spawn with the real LLM path: `real_key` is mapped to
    /// `OPENAI_API_KEY` in the child env.
    fn spawn_real(long_stream: bool, real_key: &str) -> Self {
        Self::spawn_inner(long_stream, Some(real_key))
    }

    /// Spawn with the mock that runs two same-name `bash` tool calls
    /// (tool-output streaming + per-call state isolation).
    fn spawn_two_bash_tools() -> Self {
        Self::spawn_inner_env(false, None, &[(TOOLS2_ENV, "1")])
    }

    /// Spawn with the custom-render extension tool mock.
    fn spawn_custom_tool() -> Self {
        Self::spawn_inner_env(false, None, &[(CUSTOM_TOOL_ENV, "1")])
    }

    /// Spawn with the blocking extension tool mock (abort path).
    fn spawn_slow_tool() -> Self {
        Self::spawn_inner_env(false, None, &[(SLOW_TOOL_ENV, "1")])
    }

    /// Spawn with the queue-stream mock (slow first round for queueing).
    fn spawn_queue_stream() -> Self {
        Self::spawn_inner_env(false, None, &[(QUEUE_ENV, "1")])
    }

    /// Spawn with the retry mock (first call fails with a retryable 503).
    fn spawn_retry_stream() -> Self {
        Self::spawn_inner_env(false, None, &[(RETRY_ENV, "1")])
    }

    fn spawn_retry_abort_stream() -> Self {
        Self::spawn_inner_env(false, None, &[(RETRY_ABORT_ENV, "1")])
    }

    /// Spawn with the big-stream mock (a large self-completing reply).
    fn spawn_big_stream() -> Self {
        Self::spawn_inner_env(false, None, &[(BIG_ENV, "1")])
    }

    /// Spawn with a pre-existing session file (restored-history rendering).
    fn spawn_resume(session_file: &str) -> Self {
        Self::spawn_inner_env(false, None, &[(RESUME_ENV, session_file)])
    }

    fn spawn_inner(long_stream: bool, real_key: Option<&str>) -> Self {
        Self::spawn_inner_env(long_stream, real_key, &[])
    }

    fn spawn_inner_env(
        long_stream: bool,
        real_key: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: HEIGHT,
                cols: WIDTH,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let mut cmd = CommandBuilder::new(std::env::current_exe().expect("current exe"));
        cmd.arg("--exact");
        cmd.arg("child_process_runner");
        cmd.arg("--nocapture");
        cmd.arg("--test-threads=1");
        cmd.env(CHILD_ENV, "1");
        if long_stream {
            cmd.env(LONG_ENV, "1");
        }
        for (k, v) in extra_env {
            cmd.env(*k, *v);
        }
        if let Some(key) = real_key {
            cmd.env(REAL_ENV, "1");
            cmd.env("OPENAI_API_KEY", key);
        }
        let child = pty.slave.spawn_command(cmd).expect("spawn child in pty");
        drop(pty.slave);

        let master = pty.master;
        let writer = master.take_writer().expect("pty writer");
        let mut reader = master.try_clone_reader().expect("master reader");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Self {
            writer,
            child,
            master,
            rx,
            output: Vec::new(),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("pty write");
    }

    /// Quit the TUI via the double-Ctrl+C path (both presses land inside the
    /// 500 ms window). Ctrl+D is no longer an app-level quit (see
    /// DEVIATIONS.md), so the tests must not rely on it.
    fn quit(&mut self) {
        self.write(&[0x03, 0x03]);
    }

    /// Drain any pending output into the accumulated buffer.
    fn drain(&mut self) {
        while let Ok(chunk) = self.rx.try_recv() {
            self.output.extend_from_slice(&chunk);
        }
    }

    fn rendered(&mut self) -> String {
        self.drain();
        String::from_utf8_lossy(&self.output).to_string()
    }

    /// Poll until output stops growing (app idle: no pending renders).
    fn wait_settled(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut last = self.rendered().len();
        let mut stable = 0;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            let len = self.rendered().len();
            if len == last {
                stable += 1;
                if stable >= 2 {
                    return true;
                }
            } else {
                stable = 0;
                last = len;
            }
        }
        false
    }

    /// Poll until `needle` appears in the rendered output or timeout.
    fn wait_for(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.rendered().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }

    /// Resize the PTY master (the child receives a terminal resize event).
    fn resize(&mut self, cols: u16, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty resize");
    }

    /// Wait for process exit, returning the exit code (None if it didn't exit).
    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status.exit_code() as i32);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// E2E tests
// ────────────────────────────────────────────────────────────────────────────

/// Probe: slow mock alone — does run 1 complete without any queueing?
#[test]
fn tui_probe_slow_stream_completes() {
    let mut tui = Tui::spawn_queue_stream();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    tui.write(b"first\r");
    assert!(tui.wait_for("slow", TIMEOUT), "streaming started");
    assert!(tui.wait_settled(TIMEOUT), "run 1 settled");
    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0));
}

/// Managed-tool prewarm (TS `ensureTool("fd")`/`ensureTool("rg")` at startup):
/// missing binaries are reported in the transcript as system messages.
/// `PI_OFFLINE=1` + a PATH without fd/rg + a throwaway agent dir make it
/// deterministic and network-free.
#[test]
fn tui_prewarm_reports_missing_search_binaries() {
    let agent_dir = tempfile::tempdir().expect("agent dir");
    let agent_dir_str = agent_dir.path().to_str().expect("utf8").to_string();
    let mut tui = Tui::spawn_inner_env(
        false,
        None,
        &[
            ("PI_OFFLINE", "1"),
            ("PATH", "/usr/bin:/bin"),
            ("PI_CODING_AGENT_DIR", &agent_dir_str),
        ],
    );

    // Both prewarm tasks run concurrently, so wait for each status separately.
    // TS `showManagedToolStatus` prefixes warnings with `Warning: `.
    let fd_line = "Warning: fd not found. Offline mode enabled, skipping download.";
    let rg_line = "Warning: ripgrep not found. Offline mode enabled, skipping download.";
    if !tui.wait_for(fd_line, TIMEOUT) || !tui.wait_for(rg_line, TIMEOUT) {
        let rendered = tui.rendered().replace('\u{1b}', "<esc>");
        panic!("prewarm statuses missing: {rendered}");
    }

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0));
}

/// The "working" status must track the session run lifecycle (TS
/// `isStreaming = _isAgentRunActive`): the spinner appears while the agent
/// streams and is cleared once the run settles. Regression guard: the spinner
/// used to be driven by the per-`agent.prompt()` core AgentStart/AgentEnd, so
/// it could blink off between post-run continuations and be out of sync with
/// the session's run-active flag.
#[test]
fn tui_working_status_tracks_run_lifecycle() {
    let mut tui = Tui::spawn_queue_stream();
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"first\r");
    assert!(tui.wait_for("slow", TIMEOUT), "streaming started");
    // While streaming, the working spinner is visible.
    pump(&mut tui, &mut screen);
    let streaming_snap = screen.snapshot();
    assert!(
        streaming_snap.iter().any(|r| r.contains("Working...")),
        "working spinner visible while streaming: {streaming_snap:?}"
    );

    assert!(tui.wait_settled(TIMEOUT), "run settled");
    // After the run settles, the spinner is gone.
    std::thread::sleep(Duration::from_millis(300));
    pump(&mut tui, &mut screen);
    let idle_snap = screen.snapshot();
    assert!(
        !idle_snap.iter().any(|r| r.contains("Working...")),
        "working spinner cleared after settle: {idle_snap:?}"
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0));
}

/// Full chat flow: launch → prompt visible → send message → mock reply
/// streams in → double Ctrl+C quits → clean exit code 0.
#[test]
fn tui_chat_flow_renders_mock_reply_and_quits() {
    let mut tui = Tui::spawn(false);
    assert!(
        tui.wait_for("mock-model", TIMEOUT),
        "footer rendered; got: {:?}",
        tui.rendered()
    );

    tui.write(b"hello\r");
    // The renderer emits words via cursor-positioned spans, so assert on
    // contiguous tokens rather than the full sentence.
    assert!(
        tui.wait_for("Hello", TIMEOUT),
        "mock reply streamed; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("LLM!", TIMEOUT),
        "reply finished; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
    // The TUI must have restored the terminal (left alternate screen).
    let out = tui.rendered();
    assert!(
        out.contains("\x1b[?1049l"),
        "alternate screen restored on quit: {:?}",
        out.chars().rev().take(200).collect::<String>()
    );
    // 非持久化（内存）会话不打印 resume 提示（TS `formatResumeCommand` 的
    // `isPersisted` 抑制条件）——与 `tui_quit_prints_resume_hint_for_persisted_session`
    // 成对，防止提示断言在“什么都没有被打印”的情况下也通过。
    assert!(
        !out.replace(['\r', '\n'], "")
            .contains("To resume this session:"),
        "no resume hint for an in-memory session"
    );
}

/// Clean quit after a persisted exchange must print the copy-paste resume
/// hint to the real stdout (TS `formatResumeCommand`, pi PR #5176). The
/// interactive unit tests cover the string building; this covers the wiring
/// that a user actually sees: stdout is a TTY, the session file exists on
/// disk, and the hint is printed after the alternate screen is restored —
/// the exact path where "unit tests pass but the real binary stays silent"
/// (see `crates/pi-cli/PORTING_MISTAKES.md` #1/#2).
#[test]
fn tui_quit_prints_resume_hint_for_persisted_session() {
    let mut tui = Tui::spawn_inner_env(false, None, &[(PERSIST_ENV, "1")]);
    assert!(
        tui.wait_for("mock-model", TIMEOUT),
        "footer rendered; got: {:?}",
        tui.rendered()
    );

    // 先产生一条消息让会话文件落盘：空会话不打印提示（TS 同款 exists 抑制条件）。
    tui.write(b"hello\r");
    assert!(
        tui.wait_for("LLM!", TIMEOUT),
        "mock reply streamed; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit code 0");

    // 终端宽度可能折行：去掉回车换行后断言。
    let plain = tui.rendered().replace(['\r', '\n'], "");
    assert!(
        plain.contains("To resume this session:"),
        "resume hint printed on quit; got: {:?}",
        plain.chars().rev().take(400).collect::<String>()
    );
    assert!(
        plain.contains("pi-rs --session"),
        "hint carries the resume command; got: {:?}",
        plain.chars().rev().take(400).collect::<String>()
    );
}

/// Restored session: the TUI must render the persisted history on startup
/// (TS `rebuildChatFromMessages`) — otherwise the agent context is restored
/// but the transcript looks empty.
#[test]
fn tui_resume_renders_restored_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session_file = dir
        .path()
        .join("2026-01-01T00-00-00-000000+00-00_resume-e2e.jsonl");
    let contents = concat!(
        r#"{"type":"session","version":3,"id":"resume-e2e","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"#,
        "\n",
        r#"{"type":"message","id":"m1","parent_id":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"ResumedHistoryMarker"}],"timestamp":1}}"#,
        "\n",
        r#"{"type":"message","id":"m2","parent_id":"m1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"ResumedReplyMarker"}],"api":"mock-api","provider":"mock","model":"mock-model","usage":{},"stop_reason":"stop","timestamp":2}}"#,
        "\n",
    );
    std::fs::write(&session_file, contents).expect("write session file");

    let mut tui = Tui::spawn_resume(session_file.to_str().expect("utf8 path"));
    assert!(
        tui.wait_for("ResumedHistoryMarker", TIMEOUT),
        "restored user message rendered; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("ResumedReplyMarker", TIMEOUT),
        "restored assistant message rendered; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit code 0");
}

/// Ctrl+C mid-stream must abort the long mock stream: output stops growing
/// and the TUI remains usable (no hang), then quits cleanly.
#[test]
fn tui_ctrl_c_aborts_long_stream() {
    let mut tui = Tui::spawn(true);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    tui.write(b"hello\r");
    // First chunk arrives.
    assert!(
        tui.wait_for("chunk", TIMEOUT),
        "long stream started; got: {:?}",
        tui.rendered()
    );

    tui.write(&[0x03]); // Ctrl+C: abort

    // Output must stop growing within ~2s (stream aborted, spinner stopped).
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last_len = tui.rendered().len();
    let mut stable_rounds = 0;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        let len = tui.rendered().len();
        if len == last_len {
            stable_rounds += 1;
            if stable_rounds >= 3 {
                break;
            }
        } else {
            stable_rounds = 0;
            last_len = len;
        }
    }
    assert!(
        stable_rounds >= 3,
        "output stopped after Ctrl+C; tail: {:?}",
        tui.rendered().chars().rev().take(400).collect::<String>()
    );

    // Still responsive: double Ctrl+C quits.
    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit after abort");
}

/// Message queueing flow (TS `handleFollowUp` / `handleDequeue` / pending
/// display): queue follow-ups with Alt+Enter while the agent streams, see
/// the dim pending lines, dequeue them back into the editor with Alt+Up
/// ("\n\n"-joined), then submit the restored text as one message.
#[test]
fn tui_message_queueing_flow() {
    let mut tui = Tui::spawn_queue_stream();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);

    // Run 1: slow stream (a window for queueing follow-ups).
    tui.write(b"first\r");
    assert!(
        tui.wait_for("slow", TIMEOUT),
        "run 1 streaming; got: {:?}",
        tui.rendered().chars().rev().take(400).collect::<String>()
    );

    // Queue a follow-up while streaming (Alt+Enter = legacy ESC+CR).
    tui.write(b"second");
    std::thread::sleep(Duration::from_millis(120));
    tui.write(b"\x1b\r");
    assert!(
        tui.wait_for("Follow-up: second", TIMEOUT),
        "pending follow-up line; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );

    // A second follow-up: both pending lines visible.
    tui.write(b"third");
    std::thread::sleep(Duration::from_millis(120));
    tui.write(b"\x1b\r");
    assert!(
        tui.wait_for("Follow-up: third", TIMEOUT),
        "second pending line"
    );

    // Alt+Up restores all queued texts to the editor and clears the
    // pending area (byte history still contains the old rows — assert on
    // the live screen snapshot).
    tui.write(b"\x1b[1;3A");
    std::thread::sleep(Duration::from_millis(250));
    pump(&mut tui, &mut screen);
    let snap = screen.snapshot();
    assert!(
        !snap.iter().any(|r| r.contains("Follow-up:")),
        "pending area cleared after dequeue: {snap:?}"
    );
    assert!(
        snap.iter().any(|r| r.contains("second")) && snap.iter().any(|r| r.contains("third")),
        "queued texts restored to the editor: {snap:?}"
    );

    // Run 1 finishes; queues were cleared so nothing continues.
    assert!(tui.wait_settled(TIMEOUT), "run 1 settled");

    // Enter submits the restored editor text as one message → round 2.
    tui.write(b"\r");
    assert!(
        tui.wait_for("Reply number 2", TIMEOUT),
        "restored message ran as one prompt; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );

    // Consumed messages become user bubbles (bridge MessageStart(User),
    // TS message_start role==user → addMessageToChat) and the pending
    // area stays empty.
    std::thread::sleep(Duration::from_millis(300));
    pump(&mut tui, &mut screen);
    let snap = screen.snapshot();
    assert!(
        !snap.iter().any(|r| r.contains("Follow-up:")),
        "pending area empty"
    );
    assert!(
        snap.iter().any(|r| r.contains("second")),
        "user bubble rendered"
    );
    assert!(
        snap.iter().any(|r| r.contains("Reply number 2")),
        "reply rendered"
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit");
}

/// `/compact` routes through session.compact(): on a tiny session the
/// compaction is not needed, the error surfaces via the CompactionEnd event
/// (TS: errors are emitted as events, handleCompactCommand ignores the
/// return value).
#[test]
fn tui_compact_command_surfaces_not_needed_error() {
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"/compact\r");
    assert!(
        tui.wait_for("Nothing to compact (session too small)", TIMEOUT),
        "compact error surfaced via event; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit");
}

/// Provider-retry display (TS RetryStatusIndicator + abortRetry): the mock's
/// first stream call fails with a retryable 503 → the status area shows the
/// `Retrying (1/3) in 2s... (esc to cancel)` countdown; Esc aborts the
/// backoff ("Retry failed after 1 attempts: Retry cancelled"); the next
/// message runs normally.
#[test]
fn tui_retry_countdown_and_esc_abort() {
    let mut tui = Tui::spawn_retry_stream();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"first\r");
    assert!(
        tui.wait_for("Retrying (1/3)", TIMEOUT),
        "retry countdown shown after provider error; got: {:?}",
        tui.rendered().chars().rev().take(500).collect::<String>()
    );

    // Esc aborts the backoff (TS abortRetry) → AutoRetryEnd(false) with
    // "Retry cancelled" → the failure line is surfaced.
    tui.write(b"\x1b");
    assert!(
        tui.wait_for("Retry failed after 1 attempts: Retry cancelled", TIMEOUT),
        "esc aborted the retry; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );

    // The session is usable: the next message runs (round 2 succeeds).
    tui.write(b"go\r");
    assert!(
        tui.wait_for("Reply number 2", TIMEOUT),
        "next message runs after retry abort; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit");
}

/// Abort during a retried provider attempt: TS uses the live retry counter
/// and shows `Aborted after 1 retry attempt`.
#[test]
fn tui_abort_during_retry_uses_retry_attempt_wording() {
    let mut tui = Tui::spawn_retry_abort_stream();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"first\r");
    assert!(
        tui.wait_for("retry-stream", TIMEOUT),
        "retry attempt streamed; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );
    // Ctrl+C aborts the in-flight retried request. Esc is reserved for
    // aborting the retry backoff while the retry indicator is visible.
    tui.write(b"\x03");
    assert!(
        tui.wait_for("Aborted after 1 retry attempt", TIMEOUT),
        "retry-aware abort wording; got: {:?}",
        tui.rendered().chars().rev().take(600).collect::<String>()
    );
    assert!(
        tui.rendered().contains("retry-stream"),
        "streamed partial text retained"
    );

    tui.quit();
    assert_eq!(tui.wait_exit(TIMEOUT), Some(0), "clean exit");
}

/// Tool-approval gate — approve: the `write` tool call is gated on a user
/// decision; pressing `a` runs it (marker file appears) and the turn
/// continues with the mock's text reply.
#[test]
fn tui_tool_output_streams_and_same_name_tools_stay_independent() {
    let mut tui = Tui::spawn_two_bash_tools();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    // The approval gate is disabled (tools run directly), so the two
    // same-name bash calls stream into their own rows immediately.
    tui.write(b"run the tools\r");
    assert!(
        tui.wait_for("hello-one", TIMEOUT),
        "first bash output streamed into its row; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("hello-two", TIMEOUT),
        "second same-name bash output on its own row; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("All tools done.", TIMEOUT),
        "turn finished; got: {:?}",
        tui.rendered()
    );
    // TS original: tool calls render in full — no fold aggregation. Both
    // finished bash boxes stay fully rendered (the per-call-id isolation
    // regression kept the first bash Running forever; now both show their
    // own output and neither folds into a one-row ▸ box).
    let text = tui.rendered();
    assert!(
        text.contains("hello-one") && text.contains("hello-two"),
        "both tool outputs rendered in full; got: {text:?}"
    );
    assert!(
        !text.contains("\u{25b8}"),
        "no folded one-row tool boxes; got: {text:?}"
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// Slash commands: the `/` menu appears (regression: the completer was
/// never populated), Enter picks the highlighted command, `/model` opens the
/// interactive model selector (exact matches switch directly), and `/new`
/// starts a fresh session.
#[test]
fn tui_slash_command_menu_and_feedback() {
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    // `/` opens the command menu — TS-style rows (label = command name, no
    // slash; argument hint folded into the description): the first row is
    // `→ model  <provider/model> — Select model (opens selector UI)`.
    tui.write(b"/");
    assert!(
        tui.wait_for("Select model (opens selector UI)", TIMEOUT),
        "slash menu rendered; got: {:?}",
        tui.rendered()
    );

    // Type the rest of `/help` and press Enter: the menu stays open while
    // typing (characters are inserted), Enter executes the command.
    tui.write(b"help\r");
    assert!(
        tui.wait_for("Commands: /new", TIMEOUT),
        "/help executed via the menu; got: {:?}",
        tui.rendered()
    );

    // Bare /model opens the interactive model selector (TS handleModelCommand).
    tui.write(b"/model\r");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);
    pump(&mut tui, &mut screen);
    let snap = screen.snapshot();
    assert!(
        snap.iter().any(|row| row.contains("Select Model")),
        "bare /model opens model selector: {snap:?}"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);

    // Valid model: an exact match switches directly and reports the result.
    tui.write(b"/model mock/mock-model\r");
    assert!(
        tui.wait_for("Switched to mock/mock-model", TIMEOUT),
        "model switch feedback rendered; got: {:?}",
        tui.rendered()
    );

    // Unknown model: no exact match → selector opens prefilled with the
    // search term (TS `showModelSelector(searchTerm)`), not a broken switch.
    tui.write(b"/model bogus/whatever\r");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);
    pump(&mut tui, &mut screen);
    let snap = screen.snapshot();
    assert!(
        snap.iter().any(|row| row.contains("Select Model"))
            && snap.iter().any(|row| row.contains("bogus/whatever")),
        "unknown model opens selector prefilled: {snap:?}"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);

    // /new starts a fresh session (transcript cleared, placeholder back).
    // The system message reuses a previously painted row, so ratatui's
    // diff skips the one unchanged cell (`New ses` + `ion created`);
    // assert on the contiguous fragments instead of the full sentence.
    tui.write(b"/new\r");
    assert!(
        tui.wait_for("New ses", TIMEOUT) && tui.wait_for("ion created", TIMEOUT),
        "new session message rendered; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// 扩展命令同步入队 follow-up 后，TUI 必须消费 settled 队列起一轮 run：
/// `/runprompt <text>` 只入队，模型回复出现才证明 prompt 真的交给了 agent
/// （回归：命令只 notify 不入队启动，模型永远收不到提示词）。
#[test]
fn tui_extension_command_starts_run() {
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"/runprompt hello from extension\r");
    assert!(
        tui.wait_for("LLM!", TIMEOUT),
        "extension-queued prompt run started; got: {:?}",
        tui.rendered()
    );

    // 双击 Ctrl+C 退出。
    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// End-to-end against a REAL LLM (Ollama Cloud, OpenAI-compatible endpoint).
///
/// Requires `OLLAMA_API_KEY`; skipped (with a note) when absent. Exercises
/// the full stack: TUI → interactive mode → AgentSession → default
/// stream_fn → provider HTTP → Ollama Cloud → streamed reply → render.
#[test]
fn tui_chat_flow_real_ollama() {
    let Some(key) = std::env::var("OLLAMA_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
    else {
        eprintln!("SKIP: OLLAMA_API_KEY not set — real-LLM E2E skipped");
        return;
    };

    let mut tui = Tui::spawn_real(false, &key);
    assert!(
        tui.wait_for("deepseek-v4-flash", REAL_TIMEOUT),
        "footer rendered; got: {:?}",
        tui.rendered()
    );

    tui.write(b"Reply with exactly: E2E-OK\r");
    assert!(
        tui.wait_for("E2E-OK", REAL_TIMEOUT),
        "assistant message appeared; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(REAL_TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// Slash commands registered by extensions must be routed to the extension
/// handler (not sent to the model as a plain message).
#[test]
fn tui_extension_slash_command_executes() {
    let _ = std::fs::remove_file("/tmp/tui_ext_cmd.log");
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"/testcmd hello\r");

    let deadline = Instant::now() + TIMEOUT;
    let mut executed = false;
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string("/tmp/tui_ext_cmd.log") {
            if content.contains("ran: hello") {
                executed = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(executed, "extension command handler ran with args");

    // Unknown commands fall through to the model as a plain message (the
    // user message appears on screen) rather than erroring.
    tui.write(b"/no-such-command\r");
    assert!(
        tui.wait_for("no-such-command", TIMEOUT),
        "unknown command sent as message; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// 扩展工具的中止信号全链路：工具阻塞在 `invocation.abort`，Ctrl+C 之后
/// 立刻返回到工具结果（而不是挂住），本轮 run 正常结束。
#[test]
fn tui_extension_tool_abort_signal_reaches_tool() {
    let mut tui = Tui::spawn_slow_tool();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"run the slow tool\r");
    assert!(
        tui.wait_for("custom_slow", TIMEOUT),
        "tool row rendered while running; got: {:?}",
        tui.rendered()
    );
    // 等一小会儿确认工具确实处于阻塞态，再中断。
    std::thread::sleep(Duration::from_millis(300));
    tui.write(&[0x03]); // Ctrl+C → abort

    assert!(
        tui.wait_for("SLOW-ABORTED", TIMEOUT),
        "tool observed the abort signal; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// 扩展工具自定义渲染全链路：注册 `render` 回调 → 工具调用 → TUI 按
/// `renderCall`/`renderResult` 布局绘制（标题/次要行/正文/脚注），且
/// Ctrl+O 把展开态透传给扩展。
#[test]
fn tui_custom_tool_render_uses_extension_layout() {
    let mut tui = Tui::spawn_custom_tool();
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    tui.write(b"use the custom tool\r");

    // 自定义标题（折叠态）+ 次要行：说明 TUI 走了扩展 renderer，
    // 而不是 fallback 的「工具名 + JSON args」。
    assert!(
        tui.wait_for("COLLAPSED", TIMEOUT),
        "custom title rendered; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("CUSTOM-SUB", TIMEOUT),
        "custom subtitle rendered; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("CUSTOM-BODY FINAL hello", TIMEOUT),
        "custom body uses tool output; got: {:?}",
        tui.rendered()
    );
    assert!(
        tui.wait_for("CUSTOM-FOOTER", TIMEOUT),
        "custom footer rendered; got: {:?}",
        tui.rendered()
    );
    assert!(
        !tui.rendered().contains("\"query\": \"hello\""),
        "fallback args must not render; got: {:?}",
        tui.rendered()
    );

    // Ctrl+O：展开态重新求值，扩展收到 expanded = true。
    tui.write(&[0x0f]); // Ctrl+O
    assert!(
        tui.wait_for("EXPANDED", TIMEOUT),
        "expanded render re-evaluated; got: {:?}",
        tui.rendered()
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// Extension UI bridge: `ui.confirm` renders a dialog in the TUI; Tab
/// switches to Cancel, Enter resolves it; the extension observes the result.
/// `ui.select` renders a select list; Enter resolves the choice.
#[test]
fn tui_extension_ui_dialogs_work() {
    let _ = std::fs::remove_file("/tmp/tui_ui_confirm.log");
    let _ = std::fs::remove_file("/tmp/tui_ui_select.log");
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

    // ── confirm: press Tab (→ Cancel) + Enter → false ──
    tui.write(b"/uitest\r");
    assert!(
        tui.wait_for("Confirm", TIMEOUT),
        "confirm dialog rendered; got: {:?}",
        tui.rendered()
    );
    tui.write(b"\t"); // Tab → Cancel
    tui.write(b"\r"); // Enter → resolve false
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(c) = std::fs::read_to_string("/tmp/tui_ui_confirm.log") {
            if c.contains("confirm=false") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "confirm result never arrived");
        std::thread::sleep(Duration::from_millis(40));
    }

    // ── select: Enter picks the first option (alpha) ──
    tui.write(b"/uitest\r");
    assert!(
        tui.wait_for("alpha", TIMEOUT),
        "select dialog rendered; got: {:?}",
        tui.rendered()
    );
    tui.write(b"\r"); // Enter → alpha
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(s) = std::fs::read_to_string("/tmp/tui_ui_select.log") {
            if s.contains("Some(\"alpha\")") || s.contains("Some(\"alpha\")") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "select result never arrived");
        std::thread::sleep(Duration::from_millis(40));
    }

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// Esc 不退出：对齐 TS `onEscape`——空闲时第一下只记录 double-escape
/// 时间（TS 默认弹 tree/fork 选择器，本 port 未实现，见 DEVIATIONS），
/// TUI 保持可用，双击 Ctrl+C 才退出。
#[test]
fn tui_esc_does_not_quit_and_double_ctrl_c_still_quits() {
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    tui.write(&[0x1b]); // Esc —— 不退出
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        tui.rendered().contains("mock-model"),
        "TUI still alive after Esc; tail: {:?}",
        tui.rendered().chars().rev().take(200).collect::<String>()
    );
    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "double Ctrl+C quit exit code 0");
    assert!(
        tui.rendered().contains("\x1b[?1049l"),
        "terminal restored after quit"
    );
}

/// Esc 中断长流（对齐 TS `onEscape` 的 streaming 分支）：流式输出停止增长、
/// TUI 保持响应，双击 Ctrl+C 正常退出。
#[test]
fn tui_esc_aborts_long_stream() {
    let mut tui = Tui::spawn(true);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    tui.write(b"hello\r");
    assert!(
        tui.wait_for("chunk", TIMEOUT),
        "long stream started; got: {:?}",
        tui.rendered()
    );

    tui.write(&[0x1b]); // Esc: interrupt

    // Output must stop growing within ~2s (stream aborted, spinner stopped).
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last_len = tui.rendered().len();
    let mut stable_rounds = 0;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        let len = tui.rendered().len();
        if len == last_len {
            stable_rounds += 1;
            if stable_rounds >= 3 {
                break;
            }
        } else {
            stable_rounds = 0;
            last_len = len;
        }
    }
    assert!(
        stable_rounds >= 3,
        "output stopped after Esc; tail: {:?}",
        tui.rendered().chars().rev().take(400).collect::<String>()
    );

    // Still responsive: double Ctrl+C quits.
    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit after Esc interrupt");
}

// ────────────────────────────────────────────────────────────────────────────
// Minimal ANSI screen emulator — residue detection
//
// TestBackend-based unit tests apply ratatui's diff directly, so they cannot
// catch "stale cell" bugs that only appear after the escape stream is
// rendered by a real terminal (wide-char overwrites, erase/rewrite order).
// This emulator reconstructs the physical screen from the raw bytes the
// child writes into the PTY, with faithful wide-character semantics:
//
//   - a wide glyph occupies 2 columns (continuation cell);
//   - writing ANY char over a wide glyph's span destroys the whole glyph;
//   - writes are applied at the exact cursor position (ratatui emits
//     MoveTo before every cell).
//
// `ambiguous_wide` flips East Asian ambiguous characters (— … ·) between
// width 1 (unicode-width default) and width 2 (common CJK terminals) so
// width-mismatch residue is covered too.
// ────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum TCell {
    Blank,
    /// Right half of a wide glyph at x-1.
    Cont,
    Glyph(char),
}

struct TermScreen {
    cols: u16,
    rows: u16,
    grid: Vec<Vec<TCell>>,
    cx: u16,
    cy: u16,
    ambiguous_wide: bool,
}

impl TermScreen {
    fn new(cols: u16, rows: u16, ambiguous_wide: bool) -> Self {
        Self {
            cols,
            rows,
            grid: vec![vec![TCell::Blank; cols as usize]; rows as usize],
            cx: 0,
            cy: 0,
            ambiguous_wide,
        }
    }

    /// Display width of a char: same coarse rules as `unicode-width`
    /// (default) with an "ambiguous as wide" switch for CJK terminals.
    fn char_w(&self, c: char) -> u16 {
        let cp = c as u32;
        if cp <= 0x1f || cp == 0x7f {
            return 0;
        }
        let wide = (0x1100..=0x115f).contains(&cp)
            || (0x2e80..=0x303e).contains(&cp)
            || (0x3041..=0x33ff).contains(&cp)
            || (0x3400..=0x4dbf).contains(&cp)
            || (0x4e00..=0x9fff).contains(&cp)
            || (0xa000..=0xa4cf).contains(&cp)
            || (0xac00..=0xd7a3).contains(&cp)
            || (0xf900..=0xfaff).contains(&cp)
            || (0xfe10..=0xfe19).contains(&cp)
            || (0xfe30..=0xfe6f).contains(&cp)
            || (0xff00..=0xff60).contains(&cp)
            || (0xffe0..=0xffe6).contains(&cp)
            || (0x1f300..=0x1f64f).contains(&cp)
            || (0x1f900..=0x1f9ff).contains(&cp);
        if wide {
            return 2;
        }
        if (0x2000..=0x2e7f).contains(&cp) {
            return if self.ambiguous_wide { 2 } else { 1 };
        }
        1
    }

    /// Write a char at the cursor (destroys any wide glyph overlapping the
    /// cell, exactly like a real terminal).
    fn put(&mut self, c: char) {
        let w = self.char_w(c);
        if w == 0 {
            return;
        }
        let (x, y) = (self.cx as usize, self.cy as usize);
        if x >= self.cols as usize {
            return; // ratatui never relies on wrap-around
        }
        // A wide glyph covering this cell (left half at x-1, continuation
        // at x) is destroyed by any write.
        if x > 0 && matches!(self.grid[y][x - 1], TCell::Glyph(g) if self.char_w(g) == 2) {
            self.grid[y][x - 1] = TCell::Blank;
        }
        if w == 2 {
            // A wide glyph currently at x also owns x+1 — drop it.
            if matches!(self.grid[y][x], TCell::Glyph(g) if self.char_w(g) == 2)
                && x + 1 < self.cols as usize
            {
                self.grid[y][x + 1] = TCell::Blank;
            }
            self.grid[y][x] = TCell::Glyph(c);
            if x + 1 < self.cols as usize {
                self.grid[y][x + 1] = TCell::Cont;
            }
        } else {
            if matches!(self.grid[y][x], TCell::Glyph(g) if self.char_w(g) == 2)
                && x + 1 < self.cols as usize
            {
                self.grid[y][x + 1] = TCell::Blank;
            }
            self.grid[y][x] = TCell::Glyph(c);
        }
        self.cx = (self.cx + w).min(self.cols);
    }

    fn erase_line(&mut self, from: u16, to: u16, y: u16) {
        if y >= self.rows {
            return;
        }
        let (from, to) = (from.min(self.cols), to.min(self.cols));
        let y = y as usize;
        for x in from..to {
            let x = x as usize;
            // Wide glyph at x owns x+1.
            if matches!(self.grid[y][x], TCell::Glyph(g) if self.char_w(g) == 2)
                && x + 1 < self.cols as usize
            {
                self.grid[y][x + 1] = TCell::Blank;
            }
            // Continuation cell: the wide glyph at x-1 dies with it.
            if self.grid[y][x] == TCell::Cont && x > 0 {
                self.grid[y][x - 1] = TCell::Blank;
            }
            self.grid[y][x] = TCell::Blank;
        }
    }

    fn clear_all(&mut self) {
        for y in 0..self.rows as usize {
            for x in 0..self.cols as usize {
                self.grid[y][x] = TCell::Blank;
            }
        }
    }

    /// Feed raw PTY bytes; handles incomplete escape/UTF-8 sequences that
    /// split across chunks.
    fn feed(&mut self, data: &[u8]) {
        let pending: Vec<u8> = data.to_vec();
        let mut i = 0usize;
        while i < pending.len() {
            let b = pending[i];
            match b {
                0x1b => {
                    // Need at least the byte after ESC to classify.
                    if i + 1 >= pending.len() {
                        break;
                    }
                    match pending[i + 1] {
                        b'[' => {
                            // CSI: find the final byte 0x40..=0x7e.
                            let mut j = i + 2;
                            while j < pending.len() && !(0x40..=0x7e).contains(&pending[j]) {
                                j += 1;
                            }
                            if j >= pending.len() {
                                break; // incomplete
                            }
                            self.handle_csi(&pending[i + 2..j], pending[j]);
                            i = j + 1;
                        }
                        b']' => {
                            // OSC: until BEL or ESC \ (incomplete → wait).
                            let mut j = i + 2;
                            let mut terminated = false;
                            while j < pending.len() {
                                if pending[j] == 0x07 {
                                    j += 1;
                                    terminated = true;
                                    break;
                                }
                                if pending[j] == 0x1b
                                    && j + 1 < pending.len()
                                    && pending[j + 1] == b'\\'
                                {
                                    j += 2;
                                    terminated = true;
                                    break;
                                }
                                j += 1;
                            }
                            if !terminated {
                                break;
                            }
                            i = j;
                        }
                        _ => {
                            i += 2; // ESC + one char (SS3 etc.)
                        }
                    }
                }
                0x20..=0x7e => {
                    self.put(pending[i] as char);
                    i += 1;
                }
                0x80..=0xff => {
                    // UTF-8: decode one char.
                    let len = if b & 0xe0 == 0xc0 {
                        2
                    } else if b & 0xf0 == 0xe0 {
                        3
                    } else if b & 0xf8 == 0xf0 {
                        4
                    } else {
                        1
                    };
                    if i + len > pending.len() {
                        break; // incomplete char
                    }
                    if let Ok(s) = std::str::from_utf8(&pending[i..i + len]) {
                        if let Some(c) = s.chars().next() {
                            self.put(c);
                        }
                    }
                    i += len;
                }
                _ => {
                    i += 1; // \r \n \t etc.: ignored (ratatui emits MoveTo)
                }
            }
        }
    }

    fn handle_csi(&mut self, params: &[u8], final_byte: u8) {
        let params = if params.first() == Some(&b'?') {
            &params[1..]
        } else {
            params
        };
        let nums: Vec<u16> = params
            .split(|&b| b == b';')
            .map(|p| {
                std::str::from_utf8(p)
                    .ok()
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(0)
            })
            .collect();
        match final_byte {
            b'H' | b'f' => {
                let row = nums.first().copied().filter(|&n| n > 0).unwrap_or(1);
                let col = nums.get(1).copied().filter(|&n| n > 0).unwrap_or(1);
                self.cy = (row - 1).min(self.rows.saturating_sub(1));
                self.cx = (col - 1).min(self.cols.saturating_sub(1));
            }
            b'J' => match nums.first().copied().unwrap_or(0) {
                0 => {
                    // cursor -> end of screen
                    self.erase_line(self.cx, self.cols, self.cy);
                    if self.cy + 1 < self.rows {
                        for y in (self.cy + 1)..self.rows {
                            self.erase_line(0, self.cols, y);
                        }
                    }
                }
                1 => {
                    self.erase_line(0, self.cx + 1, self.cy);
                    for y in 0..self.cy {
                        self.erase_line(0, self.cols, y);
                    }
                }
                _ => self.clear_all(),
            },
            b'K' => match nums.first().copied().unwrap_or(0) {
                0 => self.erase_line(self.cx, self.cols, self.cy),
                1 => self.erase_line(0, self.cx + 1, self.cy),
                _ => self.erase_line(0, self.cols, self.cy),
            },
            _ => {} // SGR / modes: ignored for residue detection
        }
    }

    /// Full-screen snapshot, one string per row.
    fn snapshot(&self) -> Vec<String> {
        (0..self.rows)
            .map(|y| {
                (0..self.cols)
                    .map(|x| match self.grid[y as usize][x as usize] {
                        TCell::Blank | TCell::Cont => ' ',
                        TCell::Glyph(c) => c,
                    })
                    .collect()
            })
            .collect()
    }
}

fn pump(tui: &mut Tui, screen: &mut TermScreen) {
    tui.drain();
    let bytes = std::mem::take(&mut tui.output);
    screen.feed(&bytes);
}

/// Send a long multi-line CJK message via bracketed paste, then submit,
/// and wait until the app settles (output stops growing). `wait_for` on
/// accumulated output is useless here — every turn renders "LLM!", so a
/// stale match lets the next turn race the still-running one (messages get
/// queued/restored into the editor and the snapshot is mid-flight).
fn send_long_message(tui: &mut Tui, i: usize) {
    let msg = format!(
        "这是第 {i} 条测试消息：一行比较长的中文内容用来在终端宽度下换行——破折号——和省略号……以及 mixed english words and padding padding padding padding 以及中文标点：和（括号）。\n第二行 another line with a long unbroken token aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 然后中文结尾。\n第三行：短行，收尾。\n"
    );
    let mut bytes = vec![0x1b, b'[', b'2', b'0', b'0', b'~'];
    bytes.extend_from_slice(msg.as_bytes());
    bytes.extend_from_slice(&[0x1b, b'[', b'2', b'0', b'1', b'~']);
    tui.write(&bytes);
    tui.write(b"\r"); // Enter submits the pasted text
    assert!(
        tui.wait_settled(TIMEOUT),
        "turn {i} settled; got: {:?}",
        tui.rendered().chars().rev().take(200).collect::<String>()
    );
}

fn assert_screens_eq(a: &[String], b: &[String], ctx: &str) {
    assert_eq!(a.len(), b.len(), "{ctx}: row count differs");
    for (y, (ra, rb)) in a.iter().zip(b.iter()).enumerate() {
        if ra != rb {
            let diffs: Vec<(usize, char, char)> = ra
                .chars()
                .zip(rb.chars())
                .enumerate()
                .filter(|(_, (ca, cb))| ca != cb)
                .map(|(x, (ca, cb))| (x, ca, cb))
                .take(24)
                .collect();
            let mut rows = format!("  row {y} A: {ra:?}\n  row {y} B: {rb:?}\n");
            for dy in 0..6 {
                let yy = y + dy;
                if yy < a.len() {
                    rows.push_str(&format!("  row {yy} A: {:?}\n", a[yy]));
                    rows.push_str(&format!("  row {yy} B: {:?}\n", b[yy]));
                }
            }
            panic!("{ctx}: row {y} differs at {diffs:?}\n{rows}");
        }
    }
}

/// Scroll-residue regression: scrolling up through a CJK + ASCII transcript
/// and back down must restore the exact same screen, both on a faithful
/// terminal and on a CJK terminal that renders East-ambiguous characters
/// wide. Any stale cell the diff fails to repaint breaks the invariant
/// "scroll up N+1 then down 1 == scroll up N".
#[test]
fn tui_scroll_up_down_restores_exact_screen() {
    for ambiguous_wide in [false, true] {
        let mut tui = Tui::spawn(false);
        assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");

        for i in 0..6 {
            send_long_message(&mut tui, i);
        }
        // Let post-turn status refreshes settle so the screen is static.
        std::thread::sleep(Duration::from_millis(1500));
        // The footer's context% refreshes on the 1s-throttled status tick:
        // wait one more refresh cycle, then re-settle before snapshotting.
        std::thread::sleep(Duration::from_millis(1200));
        assert!(tui.wait_settled(TIMEOUT), "footer settled");
        let mut screen = TermScreen::new(WIDTH, HEIGHT, ambiguous_wide);
        pump(&mut tui, &mut screen);
        let bottom = screen.snapshot();

        // Scroll up 3 rows with ArrowUp (empty editor = scroll up).
        for _ in 0..3 {
            tui.write(b"\x1b[A");
            std::thread::sleep(Duration::from_millis(150));
            pump(&mut tui, &mut screen);
        }
        let up3 = screen.snapshot();
        assert_ne!(
            up3, bottom,
            "amb={ambiguous_wide}: scrolling up changed the screen"
        );

        // One more scroll up, then one scroll down: must return to `up3`.
        tui.write(b"\x1b[A");
        std::thread::sleep(Duration::from_millis(150));
        pump(&mut tui, &mut screen);
        let up4 = screen.snapshot();
        assert_ne!(
            up4, up3,
            "amb={ambiguous_wide}: another scroll step moved the viewport"
        );

        tui.write(b"\x1b[B");
        std::thread::sleep(Duration::from_millis(150));
        pump(&mut tui, &mut screen);
        let back = screen.snapshot();
        assert_screens_eq(
            &back,
            &up3,
            &format!("amb={ambiguous_wide}: scroll-down-1 must restore scroll-up-N exactly"),
        );

        // Home to the top, then End back to the bottom (TS
        // `tui.altScreen.top/bottom` = home/end): the bottom screen must be
        // byte-identical to the original.
        tui.write(b"\x1b[H");
        std::thread::sleep(Duration::from_millis(200));
        pump(&mut tui, &mut screen);
        let top = screen.snapshot();
        tui.write(b"\x1b[F");
        std::thread::sleep(Duration::from_millis(200));
        pump(&mut tui, &mut screen);
        let after_g = screen.snapshot();
        if std::env::var("TUI_E2E_DEBUG").is_ok() {
            eprintln!("=== amb={ambiguous_wide} top (all rows) ===");
            for (y, r) in top.iter().enumerate() {
                eprintln!("{y:2}: {r:?}");
            }
            eprintln!("=== amb={ambiguous_wide} after G (all rows) ===");
            for (y, r) in after_g.iter().enumerate() {
                eprintln!("{y:2}: {r:?}");
            }
            eprintln!("=== amb={ambiguous_wide} bottom (all rows) ===");
            for (y, r) in bottom.iter().enumerate() {
                eprintln!("{y:2}: {r:?}");
            }
        }
        assert_screens_eq(
            &after_g,
            &bottom,
            &format!("amb={ambiguous_wide}: G (scroll-to-bottom) restores the original screen"),
        );

        tui.quit();
        let code = tui.wait_exit(TIMEOUT);
        assert_eq!(code, Some(0), "amb={ambiguous_wide}: clean exit code 0");
    }
}

/// Streaming variant: while the reply streams in ("chunk chunk ..." every
/// 200 ms), the transcript rows re-wrap and shift up every frame — the
/// heaviest diff churn for wide characters. After aborting the stream, the
/// same scroll invariants must hold (scroll-up N+1 then down 1 restores
/// exactly, and Home/End round-trips).
/// Streaming variant: while the reply streams in, the transcript rows
/// re-wrap and shift up every frame — the heaviest diff churn for wide
/// characters. After the big stream completes, the scroll invariants must
/// hold (scroll-up N+1 then down 1 restores exactly, and Home/End round-trips).
#[test]
fn tui_scroll_after_long_stream_restores_exact_screen() {
    for ambiguous_wide in [false, true] {
        let mut tui = Tui::spawn_big_stream();
        assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
        let msg = "这是流式测试消息：一行比较长的中文内容——破折号——用来在终端宽度下换行，mixed with english padding padding padding 以及中文标点：和（括号）……省略号。\n第二行 another line with a long unbroken token aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 然后中文结尾。\n第三行：短行，收尾。\n";
        let mut bytes = vec![0x1b, b'[', b'2', b'0', b'0', b'~'];
        bytes.extend_from_slice(msg.as_bytes());
        bytes.extend_from_slice(&[0x1b, b'[', b'2', b'0', b'1', b'~']);
        tui.write(&bytes);
        tui.write(b"\r");
        assert!(
            tui.wait_settled(TIMEOUT),
            "big stream completed and settled; got: {:?}",
            tui.rendered().chars().rev().take(200).collect::<String>()
        );
        // Footer context% refreshes on the 1s-throttled tick after the turn.
        std::thread::sleep(Duration::from_millis(1200));
        assert!(tui.wait_settled(TIMEOUT), "footer settled");
        let mut screen = TermScreen::new(WIDTH, HEIGHT, ambiguous_wide);
        pump(&mut tui, &mut screen);
        let bottom = screen.snapshot();

        for _ in 0..3 {
            tui.write(b"\x1b[A");
            std::thread::sleep(Duration::from_millis(150));
            pump(&mut tui, &mut screen);
        }
        let up3 = screen.snapshot();
        assert_ne!(
            up3, bottom,
            "amb={ambiguous_wide}: streaming: scroll up changed the screen"
        );

        tui.write(b"\x1b[A");
        std::thread::sleep(Duration::from_millis(150));
        pump(&mut tui, &mut screen);
        tui.write(b"\x1b[B");
        std::thread::sleep(Duration::from_millis(150));
        pump(&mut tui, &mut screen);
        assert_screens_eq(
            &screen.snapshot(),
            &up3,
            &format!("amb={ambiguous_wide}: streaming: scroll-down-1 restores scroll-up-N"),
        );

        tui.write(b"\x1b[H");
        std::thread::sleep(Duration::from_millis(200));
        pump(&mut tui, &mut screen);
        tui.write(b"\x1b[F");
        std::thread::sleep(Duration::from_millis(200));
        pump(&mut tui, &mut screen);
        assert_screens_eq(
            &screen.snapshot(),
            &bottom,
            &format!("amb={ambiguous_wide}: streaming: End restores the original bottom"),
        );

        tui.quit();
        let code = tui.wait_exit(TIMEOUT);
        assert_eq!(code, Some(0), "amb={ambiguous_wide}: clean exit code 0");
    }
}

/// Resize + scroll: after the terminal shrinks (the app must fully repaint
/// at the new width), scrolling up/down must still restore exact screens.
/// This covers the path that previously relied on `Terminal::clear()` on
/// resize — a stale backbuffer there shows up as permanent residues after
/// the window shrinks or grows again.
#[test]
fn tui_scroll_after_resize_restores_exact_screen() {
    let mut tui = Tui::spawn(false);
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    for i in 0..6 {
        send_long_message(&mut tui, i);
    }
    std::thread::sleep(Duration::from_millis(1500));
    std::thread::sleep(Duration::from_millis(1200));
    assert!(tui.wait_settled(TIMEOUT), "settled at 100 cols");
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);
    pump(&mut tui, &mut screen);
    let bottom100 = screen.snapshot();

    // Shrink the terminal: the child gets a resize event, clears, repaints
    // at 80x24.
    tui.resize(80, 24);
    assert!(tui.wait_settled(TIMEOUT), "repainted at 80 cols");
    pump(&mut tui, &mut screen);
    let bottom80 = screen.snapshot();
    // The transcript re-wrapped narrower — the screens must differ.
    assert_ne!(bottom80, bottom100, "resize changed the layout");

    // Scroll at the narrow width.
    for _ in 0..3 {
        tui.write(b"\x1b[A");
        std::thread::sleep(Duration::from_millis(150));
        pump(&mut tui, &mut screen);
    }
    let up3 = screen.snapshot();
    assert_ne!(up3, bottom80, "resize: scroll up changed the screen");

    tui.write(b"\x1b[A");
    std::thread::sleep(Duration::from_millis(150));
    pump(&mut tui, &mut screen);
    tui.write(b"\x1b[B");
    std::thread::sleep(Duration::from_millis(150));
    pump(&mut tui, &mut screen);
    assert_screens_eq(
        &screen.snapshot(),
        &up3,
        "resize: scroll-down-1 restores scroll-up-N",
    );

    // Grow back and settle at the original width.
    tui.resize(WIDTH, HEIGHT);
    assert!(tui.wait_settled(TIMEOUT), "repainted at 100 cols");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(tui.wait_settled(TIMEOUT), "settled at 100 cols again");
    pump(&mut tui, &mut screen);
    assert_screens_eq(
        &screen.snapshot(),
        &bottom100,
        "grow back restores the original 100-col bottom screen",
    );

    tui.quit();
    let code = tui.wait_exit(TIMEOUT);
    assert_eq!(code, Some(0), "clean exit code 0");
}

/// Interactive selectors (TS ModelSelector / SettingsSelector / ThemeSelector
/// / ThinkingSelector): open from slash commands / Ctrl+L, render their panel
/// and close with Esc without corrupting the input mode.
#[test]
fn tui_interactive_selectors_open_and_cancel() {
    fn wait_screen_contains(
        tui: &mut Tui,
        screen: &mut TermScreen,
        needle: &str,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            tui.wait_settled(Duration::from_millis(120));
            pump(tui, screen);
            if screen.snapshot().iter().any(|row| row.contains(needle)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }

    let agent_dir = tempfile::tempdir().expect("agent dir");
    let agent_dir_str = agent_dir.path().to_str().expect("utf8").to_string();
    let mut tui = Tui::spawn_inner_env(
        false,
        None,
        &[
            ("PI_OFFLINE", "1"),
            ("PATH", "/usr/bin:/bin"),
            ("PI_CODING_AGENT_DIR", &agent_dir_str),
        ],
    );
    assert!(tui.wait_for("mock-model", TIMEOUT), "footer rendered");
    let mut screen = TermScreen::new(WIDTH, HEIGHT, false);

    // /settings → panel with supported settings; Esc closes.
    tui.write(b"/settings\r");
    assert!(
        wait_screen_contains(&mut tui, &mut screen, "Auto-compact", TIMEOUT),
        "settings selector opened"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);
    pump(&mut tui, &mut screen);
    assert!(
        !screen
            .snapshot()
            .iter()
            .any(|row| row.contains("Auto-compact")),
        "Esc closes the settings selector: {:?}",
        screen.snapshot()
    );

    // Ctrl+L → model selector (TS app.model.select).
    tui.write(&[0x0c]);
    assert!(
        wait_screen_contains(&mut tui, &mut screen, "Select Model", TIMEOUT),
        "model selector opened"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);

    // /theme → theme selector.
    tui.write(b"/theme\r");
    assert!(
        wait_screen_contains(&mut tui, &mut screen, "Enter to select", TIMEOUT),
        "theme selector opened"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);

    // /thinking → thinking selector.
    tui.write(b"/thinking\r");
    assert!(
        wait_screen_contains(&mut tui, &mut screen, "Thinking Level", TIMEOUT),
        "thinking selector opened"
    );
    tui.write(b"\x1b");
    std::thread::sleep(Duration::from_millis(250));
    tui.wait_settled(TIMEOUT);

    tui.quit();
    assert_eq!(
        tui.wait_exit(TIMEOUT),
        Some(0),
        "clean exit after selectors"
    );
}
