//! 审批 gate（A2）：`before_tool_call` 收到 run 的 abort 信号。
//!
//! 场景：扩展在工具执行前阻塞等待人工批准，用户按下 Stop（`session.abort()`）
//! 后 hook 必须被直接唤醒（`select!` 到信号），并把这次调用变成一条 error
//! 工具结果回到模型，而不是把 turn 卡到有人点“批准”为止。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use std::sync::Arc;

use async_trait::async_trait;
use pi_agent_core::pi_ai_types::{
    assistant_message, text_block, tool_call_block, AssistantMessageEvent, Context, Message, Model,
    ModelCost, StopReason, StreamResponse, ThinkingLevel, Usage,
};
use pi_agent_core::types::StreamFn;
use pi_coding_agent::core::sdk::{create_agent_session, CreateAgentSessionOptions};
use pi_extension_api::{HookHandler, HookResult};

fn model() -> Model {
    Model {
        input_limits: None,
        prompt_cache: None,
        id: "mock-model".to_string(),
        name: "Mock Model".to_string(),
        api: "openai-completions".to_string(),
        provider: "mock".to_string(),
        base_url: "https://example.invalid/v1".to_string(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 4_096,
        sampling_params: None,
        headers: None,
        compat: None,
    }
}

/// 第一轮请求 bash 工具，第二轮把拿到的工具结果记下来再正常收尾。
fn recording_stream_fn(tool_results: Arc<std::sync::Mutex<Vec<(String, bool)>>>) -> StreamFn {
    Arc::new(
        move |model: Model,
              context: Context,
              _thinking_level: Option<ThinkingLevel>,
              _options: pi_agent_core::types::StreamFnOptions|
              -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<StreamResponse, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send,
            >,
        > {
            let tool_results = Arc::clone(&tool_results);
            Box::pin(async move {
                let response = match context.messages.last() {
                    Some(Message::ToolResult {
                        content, is_error, ..
                    }) => {
                        let text = content
                            .iter()
                            .filter_map(|block| match block {
                                pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } => {
                                    Some(text.clone())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("");
                        tool_results.lock().unwrap().push((text, *is_error));
                        assistant_message(
                            vec![text_block("done")],
                            model.api,
                            model.provider,
                            model.id,
                            Usage::default(),
                            StopReason::Stop,
                            chrono::Utc::now().timestamp_millis(),
                        )
                    }
                    _ => assistant_message(
                        vec![tool_call_block(
                            "gate-call-1".to_string(),
                            "bash".to_string(),
                            serde_json::json!({"command": "echo must-not-run"}),
                        )],
                        model.api,
                        model.provider,
                        model.id,
                        Usage::default(),
                        StopReason::ToolUse,
                        chrono::Utc::now().timestamp_millis(),
                    ),
                };
                let stop = response.stop_reason.clone();
                let stream: StreamResponse =
                    Box::new(futures::stream::iter(vec![AssistantMessageEvent::Done {
                        reason: stop,
                        message: response,
                    }]));
                Ok(stream)
            })
        },
    )
}

/// 阻塞等待人工批准的审批 gate：只被 abort 信号唤醒。
struct ApprovalGateHook {
    waiting: tokio::sync::mpsc::UnboundedSender<()>,
}

#[async_trait]
impl HookHandler for ApprovalGateHook {
    fn name(&self) -> &str {
        "approval-gate"
    }

    async fn before_tool_call(
        &self,
        _name: String,
        _args: serde_json::Value,
        _ctx: &pi_extension_api::ExtensionContext,
        mut signal: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> HookResult<(String, serde_json::Value)> {
        let _ = self.waiting.send(());
        pi_extension_api::wait_aborted(&mut signal).await;
        HookResult::Cancel("stopped while waiting for approval".to_string())
    }
}

#[tokio::test]
async fn stop_wakes_a_blocked_before_tool_call_hook() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (waiting_tx, mut waiting_rx) = tokio::sync::mpsc::unbounded_channel();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut registry = pi_extension_api::ExtensionRegistry::new();
    registry.register(
        Box::new(ApprovalGateHook {
            waiting: waiting_tx,
        }),
        pi_extension_api::create_builtin_source_info("approval-gate"),
    );

    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: tmp.path().to_string_lossy().to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(recording_stream_fn(Arc::clone(&seen))),
        enable_extensions: false,
        extension_registry: Some(registry),
        persist_session: false,
        ..Default::default()
    })
    .await
    .expect("create_agent_session failed");
    let session = Arc::new(session);

    let runner = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.prompt("please run bash", None).await })
    };

    // 等 hook 真正进入等待，再模拟用户按下 Stop。
    tokio::time::timeout(std::time::Duration::from_secs(5), waiting_rx.recv())
        .await
        .expect("hook never started")
        .expect("waiting channel closed");
    session.abort().await;

    tokio::time::timeout(std::time::Duration::from_secs(5), runner)
        .await
        .expect("run must settle after Stop")
        .expect("prompt task panicked")
        .expect("aborted run still returns Ok");

    let tool_results = seen.lock().unwrap().clone();
    assert_eq!(
        tool_results.len(),
        1,
        "model must see exactly one tool result"
    );
    let (text, is_error) = &tool_results[0];
    assert!(
        *is_error,
        "aborted gate must produce an error tool result, got: {text}"
    );
    // The loop checks the signal immediately after the hook returns (TS
    // v0.87.1), so an aborted gate surfaces as "Operation aborted" rather than
    // the hook's own cancel reason — either way it is an error result.
    assert!(
        text.contains("stopped while waiting for approval") || text.contains("Operation aborted"),
        "tool result must report the interruption, got: {text}"
    );
    assert!(
        !text.contains("must-not-run\n"),
        "the blocked tool must not have executed, got: {text}"
    );
}

/// 阻止结果带 `terminate: true` 时，本轮工具批次结束后不再请求模型
/// （`before_tool_call` → `BeforeToolCallResult.terminate` → batch 提前结束）。
struct TerminatingGateHook;

#[async_trait]
impl HookHandler for TerminatingGateHook {
    fn name(&self) -> &str {
        "terminating-gate"
    }

    async fn before_tool_call(
        &self,
        _name: String,
        _args: serde_json::Value,
        _ctx: &pi_extension_api::ExtensionContext,
        _signal: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> HookResult<(String, serde_json::Value)> {
        HookResult::Blocked(pi_extension_api::HookBlock {
            reason: "denied by user".to_string(),
            terminate: true,
        })
    }
}

#[tokio::test]
async fn blocked_result_with_terminate_stops_the_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 每次都要求工具调用：只要 loop 再请求一次模型，计数就会变成 2。
    let stream_fn: StreamFn = {
        let calls = Arc::clone(&calls);
        Arc::new(move |model: Model, _context: Context, _thinking, _opts| {
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = assistant_message(
                    vec![tool_call_block(
                        "gate-call-2".to_string(),
                        "bash".to_string(),
                        serde_json::json!({"command": "echo never"}),
                    )],
                    model.api,
                    model.provider,
                    model.id,
                    Usage::default(),
                    StopReason::ToolUse,
                    chrono::Utc::now().timestamp_millis(),
                );
                let stream: StreamResponse =
                    Box::new(futures::stream::iter(vec![AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: response,
                    }]));
                Ok(stream)
            })
        })
    };

    let mut registry = pi_extension_api::ExtensionRegistry::new();
    registry.register(
        Box::new(TerminatingGateHook),
        pi_extension_api::create_builtin_source_info("terminating-gate"),
    );
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: tmp.path().to_string_lossy().to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(stream_fn),
        enable_extensions: false,
        extension_registry: Some(registry),
        persist_session: false,
        ..Default::default()
    })
    .await
    .expect("create_agent_session failed");

    session
        .prompt("please run bash", None)
        .await
        .expect("prompt");

    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a terminating block must not trigger another model request"
    );
    let tool_result = session
        .get_messages()
        .await
        .into_iter()
        .find_map(|message| match message {
            pi_agent_core::types::AgentMessage::ToolResult {
                content, is_error, ..
            } => Some((content, is_error)),
            _ => None,
        })
        .expect("blocked call still produces a tool result");
    assert!(tool_result.1, "blocked call must be an error result");
    let text = tool_result
        .0
        .iter()
        .filter_map(|block| match block {
            pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<String>();
    assert!(text.contains("denied by user"), "got: {text}");
}
