//! 队列项单条撤回（A1）：队列项带稳定 id，可按 id 撤回；
//! `queue_update` 带上 id（`steeringItems` / `followUpItems`）。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use std::sync::Arc;

use futures::StreamExt;
use pi_agent_core::pi_ai_types::{
    assistant_message, text_block, AssistantMessageEvent, Context, Message, Model, ModelCost,
    StopReason, StreamResponse, Usage,
};
use pi_agent_core::types::StreamFn;
use pi_coding_agent::core::agent_session::{AgentSession, AgentSessionEvent, PendingQueueItem};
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

/// 立刻返回一段文本的 mock LLM（不产生工具调用）。
fn plain_stream_fn() -> StreamFn {
    Arc::new(move |model: Model, _context: Context, _thinking, _opts| {
        Box::pin(async move {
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

/// 把每次请求的消息文本摊平，供断言“被撤回的输入没有送到模型”。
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

struct Gate {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Notify>,
}

/// mock LLM：第一次调用先通知测试“开始流式输出了”，再卡在 `release` 上，
/// 让测试能在 run 进行中操作队列；后续调用直接收尾（否则队列里剩下的输入
/// 被消费后又要等同一个门）。
fn gated_stream_fn(
    gate: Gate,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> StreamFn {
    Arc::new(move |model: Model, context: Context, _thinking, _opts| {
        let started = gate.started.clone();
        let release = Arc::clone(&gate.release);
        let seen = Arc::clone(&seen);
        let first = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        Box::pin(async move {
            seen.lock().unwrap().push(flatten_context(&context));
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
            let done = AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: response,
            };
            let stream: StreamResponse = if first {
                Box::new(
                    futures::stream::once(async move {
                        release.notified().await;
                        done
                    })
                    .boxed(),
                )
            } else {
                Box::new(futures::stream::iter(vec![done]))
            };
            Ok(stream)
        })
    })
}

async fn session_with(stream_fn: StreamFn) -> (AgentSession, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (session, _result) = create_agent_session(CreateAgentSessionOptions {
        cwd: tmp.path().to_string_lossy().to_string(),
        agent_dir: Some(tmp.path().to_string_lossy().to_string()),
        model: Some(model()),
        thinking_level: Some("off".to_string()),
        stream_fn: Some(stream_fn),
        enable_extensions: false,
        persist_session: false,
        ..Default::default()
    })
    .await
    .expect("create_agent_session failed");
    (session, tmp)
}

/// 订阅队列事件，返回一个可读的事件日志。
fn record_queue_updates(
    session: &AgentSession,
) -> Arc<std::sync::Mutex<Vec<(Vec<String>, Vec<String>)>>> {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    session.subscribe_session_events(Arc::new(move |event: AgentSessionEvent| {
        if let AgentSessionEvent::QueueUpdate {
            steering,
            follow_up,
            steering_items,
            follow_up_items,
        } = event
        {
            // 事件里的 items 必须与纯文本数组一一对应（前者是后者 + id）。
            assert_eq!(
                steering,
                steering_items
                    .iter()
                    .map(|i| i.text.clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                follow_up,
                follow_up_items
                    .iter()
                    .map(|i| i.text.clone())
                    .collect::<Vec<_>>()
            );
            sink.lock().unwrap().push((steering, follow_up));
        }
    }));
    log
}

#[tokio::test]
async fn withdraw_steering_removes_one_item_and_keeps_the_rest() {
    let (session, _tmp) = session_with(plain_stream_fn()).await;
    let updates = record_queue_updates(&session);

    session.steer("first", None).await.expect("steer first");
    session.steer("second", None).await.expect("steer second");
    session.follow_up("later", None).await.expect("follow up");

    let steering = session.get_steering_items();
    assert_eq!(
        steering.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
        vec!["first", "second"]
    );
    // id 稳定且两个队列不撞车。
    let (first, second) = (steering[0].id.clone(), steering[1].id.clone());
    assert_ne!(first, second);
    assert!(first.starts_with("steer-"), "got {first}");
    let follow_up = session.get_follow_up_items();
    assert!(
        follow_up[0].id.starts_with("follow-up-"),
        "got {:?}",
        follow_up[0].id
    );
    assert_eq!(session.pending_message_count(), 3);

    // 撤回中间那条：只剩 first（id 不变）和 follow-up。
    let withdrawn = session
        .withdraw_steering(&second)
        .await
        .expect("second is queued");
    assert_eq!(
        withdrawn,
        PendingQueueItem {
            id: second.clone(),
            text: "second".to_string()
        }
    );
    assert_eq!(
        session.get_steering_items(),
        vec![PendingQueueItem {
            id: first.clone(),
            text: "first".to_string()
        }],
        "the remaining item keeps its id and order"
    );
    assert_eq!(session.get_follow_up_messages(), vec!["later".to_string()]);
    assert_eq!(session.pending_message_count(), 2);

    // 每次撤回都发一条 queue_update，最后一条反映撤回后的队列。
    let log = updates.lock().unwrap().clone();
    assert_eq!(
        log.last().unwrap(),
        &(vec!["first".to_string()], vec!["later".to_string()])
    );

    // 同一条不能再撤一次，且不影响其它队列。
    assert!(session.withdraw_steering(&second).await.is_none());
    assert!(session.withdraw_steering(&follow_up[0].id).await.is_none());
    assert_eq!(session.pending_message_count(), 2);

    // 统一入口按 id 命中各自的队列。
    let withdrawn = session
        .withdraw_queued(&follow_up[0].id)
        .await
        .expect("follow-up is queued");
    assert_eq!(withdrawn.text, "later");
    assert!(session.get_follow_up_items().is_empty());
    let withdrawn = session.withdraw_queued(&first).await.expect("steer left");
    assert_eq!(withdrawn.text, "first");
    assert_eq!(session.pending_message_count(), 0);

    // 未知 id 是空操作。
    assert!(session.withdraw_queued("steer-404").await.is_none());
}

#[tokio::test]
async fn withdrawn_item_is_never_delivered_to_the_model() {
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gate = Gate {
        started: started_tx,
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let release = Arc::clone(&gate.release);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (session, _tmp) =
        session_with(gated_stream_fn(gate, Arc::clone(&seen), Arc::clone(&calls))).await;
    let session = Arc::new(session);

    let runner = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.prompt("start", None).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
        .await
        .expect("run never started streaming")
        .expect("started channel closed");

    // run 进行中入队两条 steering，撤回第一条。
    session.steer("withdrawn input", None).await.expect("steer");
    session.steer("kept input", None).await.expect("steer");
    let queued = session.get_steering_items();
    assert_eq!(queued.len(), 2);
    let withdrawn = session
        .withdraw_steering(&queued[0].id)
        .await
        .expect("first queued item");
    assert_eq!(withdrawn.text, "withdrawn input");

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), runner)
        .await
        .expect("run must settle")
        .expect("prompt task panicked")
        .expect("prompt must succeed");

    let contexts = seen.lock().unwrap().clone();
    assert!(
        contexts.iter().all(|c| !c.contains("withdrawn input")),
        "withdrawn input must never reach the model, saw: {contexts:?}"
    );
    assert!(
        contexts.iter().any(|c| c.contains("kept input")),
        "the remaining queued input is still delivered, saw: {contexts:?}"
    );
}
