//! 崩溃续跑（A3）：单写者会话语义 + `pending_run_state()` / `resume_pending()`。
//!
//! 崩溃现场用会话文件模拟：末尾 assistant 请求了两个工具，只有一个工具结果
//! 落盘 —— 进程就是在两个工具之间死掉的。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use std::sync::Arc;

use pi_agent_core::pi_ai_types::{
    assistant_message, text_block, AssistantMessageEvent, Context, Message, Model, ModelCost,
    StopReason, StreamResponse, Usage,
};
use pi_agent_core::types::{AgentMessage, StreamFn};
use pi_coding_agent::core::agent_session::{
    AgentSession, PendingToolCall, INTERRUPTED_TOOL_RESULT_TEXT,
};
use pi_coding_agent::core::sdk::{create_agent_session, CreateAgentSessionOptions};
use pi_coding_agent::core::session_manager::SessionManager;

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

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User {
        content: vec![text_block(text)],
        timestamp: 1,
    }
}

fn assistant_with_tool_calls(calls: &[(&str, &str)]) -> AgentMessage {
    AgentMessage::Assistant {
        content: calls
            .iter()
            .map(
                |(id, command)| pi_agent_core::pi_ai_types::ContentBlock::ToolCall {
                    id: (*id).to_string(),
                    name: "bash".to_string(),
                    arguments: serde_json::json!({"command": command}),
                    thought_signature: None,
                    namespace: None,
                },
            )
            .collect(),
        api: "openai-completions".to_string(),
        provider: "mock".to_string(),
        model: "mock-model".to_string(),
        usage: Usage::default(),
        stop_reason: Some(StopReason::ToolUse),
        error_message: None,
        timestamp: 2,
    }
}

fn tool_result_message(tool_call_id: &str, text: &str) -> AgentMessage {
    AgentMessage::ToolResult {
        tool_call_id: tool_call_id.to_string(),
        tool_name: "bash".to_string(),
        content: vec![text_block(text)],
        details: serde_json::json!({}),
        is_error: false,
        usage: None,
        timestamp: 3,
    }
}

fn flatten_context(context: &Context) -> String {
    let mut out = String::new();
    for message in &context.messages {
        match message {
            Message::User { content, .. }
            | Message::Assistant { content, .. }
            | Message::ToolResult { content, .. } => {
                for block in content {
                    if let pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } = block {
                        out.push_str(text);
                        out.push('\n');
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn recording_stream_fn(seen: Arc<std::sync::Mutex<Vec<String>>>) -> StreamFn {
    Arc::new(move |model: Model, context: Context, _thinking, _opts| {
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            seen.lock().unwrap().push(flatten_context(&context));
            let response = assistant_message(
                vec![text_block("recovered")],
                model.api,
                model.provider,
                model.id,
                Usage::default(),
                StopReason::Stop,
                chrono::Utc::now().timestamp_millis(),
            );
            let stream: StreamResponse =
                Box::new(futures::stream::iter(vec![AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: response,
                }]));
            Ok(stream)
        })
    })
}

/// 造一个会话文件；`crash_after_first_result` 为真时只落盘第一个工具结果。
fn write_session_file(path: &std::path::Path, tmp: &tempfile::TempDir) -> String {
    let cwd = tmp.path().to_string_lossy().to_string();
    let session_dir = tmp.path().join("sessions");
    let mut mgr = SessionManager::new(
        &cwd,
        &session_dir.to_string_lossy(),
        Some(&path.to_string_lossy()),
        true,
        None,
    );
    mgr.append_message(serde_json::to_value(user_message("run two tools")).unwrap());
    mgr.append_message(
        serde_json::to_value(assistant_with_tool_calls(&[
            ("call-1", "echo one"),
            ("call-2", "echo two"),
        ]))
        .unwrap(),
    );
    // 进程在第一个工具返回后就死了：只有 call-1 的结果落了盘。
    mgr.append_message(serde_json::to_value(tool_result_message("call-1", "one")).unwrap());
    cwd
}

async fn session_from_file(
    path: &std::path::Path,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
) -> AgentSession {
    let cwd = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mgr = SessionManager::open_exclusive(&path.to_string_lossy(), None, None)
        .expect("session file must be writable");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: cwd.clone(),
        agent_dir: Some(cwd),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(recording_stream_fn(seen)),
        enable_extensions: false,
        persist_session: true,
        session_manager: Some(mgr),
        ..Default::default()
    })
    .await
    .expect("create_agent_session failed");
    session
}

#[tokio::test]
async fn resume_pending_repairs_the_dangling_tool_call_and_continues() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("crashed.jsonl");
    write_session_file(&path, &tmp);

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let session = session_from_file(&path, Arc::clone(&seen)).await;

    // 崩溃现场：call-2 没等到结果，且上下文需要继续。
    let state = session.pending_run_state().await;
    assert_eq!(
        state.dangling_tool_calls,
        vec![PendingToolCall {
            id: "call-2".to_string(),
            name: "bash".to_string()
        }]
    );
    assert!(state.needs_continuation);
    assert!(state.has_pending_work());

    let report = session.resume_pending().await.expect("resume");
    assert_eq!(report.repaired_tool_calls.len(), 1);
    assert_eq!(report.repaired_tool_calls[0].id, "call-2");
    assert!(report.continued, "the run must be driven to settled");

    // 模型看到补上的 error 结果，而不是重跑 call-2 的命令。
    let contexts = seen.lock().unwrap().clone();
    assert_eq!(contexts.len(), 1, "resume issues one continuation request");
    assert!(
        contexts[0].contains(INTERRUPTED_TOOL_RESULT_TEXT),
        "the interrupted tool result reaches the model: {}",
        contexts[0]
    );
    assert!(
        !contexts[0].contains("echo two"),
        "the crashed tool must not be re-executed: {}",
        contexts[0]
    );

    // 补完之后会话是干净的：再 resume 什么都不做。
    assert!(!session.pending_run_state().await.has_pending_work());
    let second = session.resume_pending().await.expect("second resume");
    assert_eq!(second.repaired_tool_calls.len(), 0);
    assert!(!second.continued);
    assert_eq!(seen.lock().unwrap().len(), 1);

    // 修补结果也落盘了：重新打开仍能看到它。
    let reopened = SessionManager::open_read_only(&path.to_string_lossy(), None, None);
    let text = serde_json::to_string(&reopened.build_session_projection().messages).unwrap();
    assert!(
        text.contains("Tool execution was interrupted"),
        "repaired result is durable: {text}"
    );
}

#[tokio::test]
async fn a_settled_session_has_no_pending_work() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("clean.jsonl");
    let cwd = tmp.path().to_string_lossy().to_string();
    let session_dir = tmp.path().join("sessions");
    {
        let mut mgr = SessionManager::new(
            &cwd,
            &session_dir.to_string_lossy(),
            Some(&path.to_string_lossy()),
            true,
            None,
        );
        mgr.append_message(serde_json::to_value(user_message("hi")).unwrap());
        mgr.append_message(
            serde_json::to_value(AgentMessage::Assistant {
                content: vec![text_block("hello")],
                api: "openai-completions".to_string(),
                provider: "mock".to_string(),
                model: "mock-model".to_string(),
                usage: Usage::default(),
                stop_reason: Some(StopReason::Stop),
                error_message: None,
                timestamp: 2,
            })
            .unwrap(),
        );
    }

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let session = session_from_file(&path, Arc::clone(&seen)).await;
    let state = session.pending_run_state().await;
    assert!(!state.has_pending_work(), "got {state:?}");
    let report = session.resume_pending().await.expect("resume");
    assert!(report.repaired_tool_calls.is_empty());
    assert!(!report.continued);
    assert!(
        seen.lock().unwrap().is_empty(),
        "a finished session must not issue a model request"
    );
}

/// 单写者语义：同一会话第二个 `open_exclusive` 被拒；只读打开可以与写者共存
/// 且永不落盘。
#[test]
fn single_writer_lock_and_read_only_open() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("locked.jsonl");
    let writer = SessionManager::open_exclusive(&path.to_string_lossy(), None, None)
        .expect("first writer gets the lock");

    let err = match SessionManager::open_exclusive(&path.to_string_lossy(), None, None) {
        Ok(_) => panic!("second writer must be rejected"),
        Err(err) => err,
    };
    assert!(
        err.contains("already open for writing"),
        "error must explain the conflict: {err}"
    );

    let mut reader = SessionManager::open_read_only(&path.to_string_lossy(), None, None);
    assert!(!reader.is_writable());
    let before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    reader.append_message(serde_json::json!({"role": "user", "content": "ignored"}));
    let after = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(before, after, "a read-only manager must never write");

    // 写者释放后锁才空出来。
    drop(writer);
    let reopened = SessionManager::open_exclusive(&path.to_string_lossy(), None, None);
    assert!(reopened.is_ok(), "lock is released with the writer");
}
