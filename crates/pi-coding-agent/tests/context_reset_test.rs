//! 上下文 handoff / reset（A4）：`reset_context(note)` 开启新上下文，
//! 下一次请求从新上下文开始（带交接说明），旧的对话不再进模型上下文。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use std::sync::Arc;

use futures::StreamExt;

use pi_agent_core::pi_ai_types::{
    assistant_message, text_block, AssistantMessageEvent, Context, Message, Model, ModelCost,
    StopReason, StreamResponse, Usage,
};
use pi_agent_core::types::StreamFn;
use pi_coding_agent::core::agent_session::AgentSession;
use pi_coding_agent::core::sdk::{create_agent_session, CreateAgentSessionOptions};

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

/// 记录每次请求的上下文后正常收尾的 mock LLM。
fn recording_stream_fn(seen: Arc<std::sync::Mutex<Vec<String>>>) -> StreamFn {
    Arc::new(move |model: Model, context: Context, _thinking, _opts| {
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            seen.lock().unwrap().push(flatten_context(&context));
            let response = assistant_message(
                vec![text_block("done")],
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

async fn session_with(stream_fn: StreamFn, tmp: &tempfile::TempDir) -> (AgentSession, String) {
    let session_file = tmp.path().join("context-reset.jsonl");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: tmp.path().to_string_lossy().to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(stream_fn),
        enable_extensions: false,
        persist_session: true,
        session_file: Some(session_file.to_string_lossy().to_string()),
        ..Default::default()
    })
    .await
    .expect("create_agent_session failed");
    (session, session_file.to_string_lossy().to_string())
}

#[tokio::test]
async fn reset_context_starts_a_fresh_context_with_a_handoff_note() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (session, session_file) = session_with(recording_stream_fn(Arc::clone(&seen)), &tmp).await;

    session
        .prompt("remember the magic word pineapple", None)
        .await
        .expect("turn 1");
    assert_eq!(seen.lock().unwrap().len(), 1);

    session
        .reset_context(Some("handoff: the user is now working on task B"))
        .await
        .expect("reset_context");

    // 内存上下文只剩交接说明（system 基线若存在则在其前）。
    let messages = session.get_messages().await;
    let handoff = messages
        .iter()
        .find_map(|m| match m {
            pi_agent_core::types::AgentMessage::User { content, .. } => {
                content.iter().find_map(|b| match b {
                    pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("handoff message is in the new context");
    assert_eq!(
        handoff,
        "[Context Handoff]\nhandoff: the user is now working on task B"
    );
    assert!(
        !serde_json::to_string(&messages)
            .unwrap()
            .contains("pineapple"),
        "pre-reset turns are gone from the live context"
    );

    session.prompt("now do task B", None).await.expect("turn 2");
    let contexts = seen.lock().unwrap().clone();
    assert_eq!(contexts.len(), 2);
    let second = &contexts[1];
    assert!(
        !second.contains("pineapple"),
        "the model must not see pre-reset turns: {second}"
    );
    assert!(
        second.contains("handoff: the user is now working on task B"),
        "the handoff note seeds the new context: {second}"
    );
    assert!(second.contains("now do task B"), "got {second}");

    // 重开同一个会话文件：从 reset 边界重建，旧历史不会回来。
    let reopened_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (reopened, _) = create_agent_session(CreateAgentSessionOptions {
        cwd: tmp.path().to_string_lossy().to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(recording_stream_fn(Arc::clone(&reopened_seen))),
        enable_extensions: false,
        persist_session: true,
        session_file: Some(session_file.clone()),
        ..Default::default()
    })
    .await
    .expect("reopen session");
    let restored = serde_json::to_string(&reopened.get_messages().await).unwrap();
    assert!(
        !restored.contains("pineapple"),
        "reopening must resume from the reset boundary: {restored}"
    );
    assert!(
        restored.contains("handoff: the user is now working on task B"),
        "the handoff note survives the reload: {restored}"
    );
}

#[tokio::test]
async fn reset_context_rejects_while_a_run_is_in_flight() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let stream_fn: StreamFn = {
        let release = Arc::clone(&release);
        Arc::new(move |model: Model, _context: Context, _thinking, _opts| {
            let started = started_tx.clone();
            let release = Arc::clone(&release);
            Box::pin(async move {
                let _ = started.send(());
                let response = assistant_message(
                    vec![text_block("done")],
                    model.api,
                    model.provider,
                    model.id,
                    Usage::default(),
                    StopReason::Stop,
                    chrono::Utc::now().timestamp_millis(),
                );
                let stream: StreamResponse = Box::new(
                    futures::stream::once(async move {
                        release.notified().await;
                        AssistantMessageEvent::Done {
                            reason: StopReason::Stop,
                            message: response,
                        }
                    })
                    .boxed(),
                );
                Ok(stream)
            })
        })
    };
    let (session, _file) = session_with(stream_fn, &tmp).await;
    let session = Arc::new(session);

    let runner = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.prompt("in flight", None).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
        .await
        .expect("run never started")
        .expect("started channel closed");

    let err = session
        .reset_context(Some("too early"))
        .await
        .expect_err("reset must be rejected while a run is in flight");
    assert!(err.contains("in progress"), "error must explain why: {err}");

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), runner)
        .await
        .expect("run must settle")
        .expect("prompt task panicked")
        .expect("prompt must succeed");

    // 跑完就能换上下文了。
    session
        .reset_context(None)
        .await
        .expect("reset after settle");
    assert!(
        !serde_json::to_string(&session.get_messages().await)
            .unwrap()
            .contains("in flight"),
        "context is empty after a note-less reset"
    );
}
