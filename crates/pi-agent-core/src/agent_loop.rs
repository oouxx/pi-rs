use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::Stream;
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::pi_ai_types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Model, StopReason, ThinkingLevel,
    ToolExecutionMode, Usage,
};
use crate::types::{
    AfterToolCallContext, AfterToolCallFn, AgentContext, AgentEvent, AgentEventSink, AgentMessage,
    AgentRequestUpdate, AgentToolCall, AgentToolResult, AgentTurnContext, AgentTurnDecision,
    BeforeToolCallContext, BeforeToolCallFn, ConvertToLlmFn, FinishTurnFn, GetFollowUpMessagesFn,
    GetSteeringMessagesFn, PrepareNextTurnFn, PrepareRequestContext, PrepareRequestFn, StreamFn,
    StreamFnOptions, ToolExecutionError, TransformContextFn,
};

/// Check whether the signal watch has received an abort (true) value.
fn is_aborted(signal: &Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    signal.as_ref().map(|rx| *rx.borrow()).unwrap_or(false)
}

enum PreparedOrImmediate {
    Prepared {
        tool: Arc<crate::types::DynTool>,
        tool_call: AgentToolCall,
        args: serde_json::Value,
    },
    Immediate {
        result: AgentToolResult<serde_json::Value>,
        is_error: bool,
    },
}

struct ExecutedToolCallOutcome {
    result: AgentToolResult<serde_json::Value>,
    is_error: bool,
}

struct FinalizedToolCallOutcome {
    tool_call: AgentToolCall,
    result: AgentToolResult<serde_json::Value>,
    is_error: bool,
}

struct ExecutedToolCallBatch {
    messages: Vec<AgentMessage>,
    terminate: bool,
}

fn create_error_tool_result(message: &str) -> AgentToolResult<serde_json::Value> {
    AgentToolResult {
        content: vec![ContentBlock::Text {
            text: message.to_string(),
            text_signature: None,
        }],
        details: serde_json::Value::Object(Default::default()),
        usage: None,
        terminate: None,
        structured_content: None,
    }
}

fn should_terminate_tool_batch(finalized_calls: &[FinalizedToolCallOutcome]) -> bool {
    !finalized_calls.is_empty()
        && finalized_calls
            .iter()
            .all(|f| f.result.terminate == Some(true))
}

use crate::tool_validation::validate_tool_arguments;

fn prepare_tool_call_arguments(
    tool: &crate::types::DynTool,
    tool_call: &AgentToolCall,
) -> AgentToolCall {
    if let Some(prepare) = &tool.prepare_arguments {
        let prepared = prepare(&tool_call.arguments);
        if serde_json::to_value(&prepared).unwrap_or_default() == tool_call.arguments {
            return tool_call.clone();
        }
        AgentToolCall {
            id: tool_call.id.clone(),
            name: tool_call.name.clone(),
            arguments: serde_json::to_value(&prepared)
                .unwrap_or_else(|_| tool_call.arguments.clone()),
        }
    } else {
        tool_call.clone()
    }
}

async fn prepare_tool_call(
    current_context: &Arc<AgentContext>,
    assistant_message: &AgentMessage,
    tool_call: &AgentToolCall,
    before_tool_call: &Option<BeforeToolCallFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
) -> PreparedOrImmediate {
    let tool = current_context
        .tools
        .as_ref()
        .and_then(|tools| tools.iter().find(|t| t.name == tool_call.name));

    let tool = match tool {
        Some(t) => t,
        None => {
            return PreparedOrImmediate::Immediate {
                result: create_error_tool_result(&format!("Tool {} not found", tool_call.name)),
                is_error: true,
            };
        }
    };

    let prepared_tool_call = prepare_tool_call_arguments(tool, tool_call);
    let validated_args =
        match validate_tool_arguments(&tool.parameters_schema, &prepared_tool_call.arguments) {
            Ok(args) => args,
            Err(error) => {
                // Match v0.87.1: a schema failure becomes an error tool result
                // instead of reaching the tool implementation.
                return PreparedOrImmediate::Immediate {
                    result: create_error_tool_result(&format!(
                        "Validation failed for tool \"{}\":\n  - {}\n\nReceived arguments:\n{}",
                        tool_call.name,
                        error,
                        serde_json::to_string_pretty(&prepared_tool_call.arguments)
                            .unwrap_or_default()
                    )),
                    is_error: true,
                };
            }
        };

    if let Some(before_fn) = before_tool_call {
        let ctx = BeforeToolCallContext {
            assistant_message: assistant_message.clone(),
            tool_call: tool_call.clone(),
            args: validated_args.clone(),
            context: Arc::clone(current_context),
        };
        let result = before_fn(ctx, signal.clone()).await;
        // v0.87.1 checks the signal immediately after the before hook: an
        // abort raised inside `beforeToolCall` must not execute the tool.
        if is_aborted(signal) {
            return PreparedOrImmediate::Immediate {
                result: create_error_tool_result("Operation aborted"),
                is_error: true,
            };
        }
        if let Some(before_result) = result {
            if before_result.block {
                // TS 0.84.1 (#7715): a blocked result can carry
                // `terminate: true` to participate in the batch
                // early-termination rule (skip the follow-up model call
                // when every finalized result in the batch terminates).
                let mut err_result = create_error_tool_result(
                    before_result
                        .reason
                        .as_deref()
                        .unwrap_or("Tool execution was blocked"),
                );
                if before_result.terminate == Some(true) {
                    err_result.terminate = Some(true);
                }
                return PreparedOrImmediate::Immediate {
                    result: err_result,
                    is_error: true,
                };
            }
            // Apply modified args from extension hooks
            if let Some(modified_args) = before_result.modified_args {
                return PreparedOrImmediate::Prepared {
                    tool: tool.clone(),
                    tool_call: prepared_tool_call,
                    args: modified_args,
                };
            }
        }
    }

    // v0.87.1's second check: abort may also have been raised by the
    // argument-preparation path.
    if is_aborted(signal) {
        return PreparedOrImmediate::Immediate {
            result: create_error_tool_result("Operation aborted"),
            is_error: true,
        };
    }

    PreparedOrImmediate::Prepared {
        tool: tool.clone(),
        tool_call: prepared_tool_call,
        args: validated_args,
    }
}

async fn execute_prepared_tool_call(
    tool: &crate::types::DynTool,
    tool_call: &AgentToolCall,
    args: &serde_json::Value,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
) -> ExecutedToolCallOutcome {
    let tool_call_id = tool_call.id.clone();
    let tool_name = tool_call.name.clone();
    let args_clone = args.clone();
    let emit_clone = emit.clone();

    // Track whether we are still accepting updates (matches TS `acceptingUpdates`)
    let accepting_updates = Arc::new(AtomicBool::new(true));
    let au = accepting_updates.clone();
    // Counter for pending update tasks so we can wait for them after execution
    let pending_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let pc = pending_count.clone();

    let on_update: Option<Arc<dyn Fn(AgentToolResult<serde_json::Value>) + Send + Sync>> =
        Some(Arc::new(move |partial_result| {
            // Ignore updates after tool has settled (matches TS `if (!acceptingUpdates) return;`)
            if !au.load(Ordering::SeqCst) {
                return;
            }
            let emit = emit_clone.clone();
            let tool_call_id = tool_call_id.clone();
            let tool_name = tool_name.clone();
            let args = args_clone.clone();
            let pc = pc.clone();
            pc.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                emit(AgentEvent::ToolExecutionUpdate {
                    tool_call_id,
                    tool_name,
                    args,
                    partial_result: serde_json::to_value(&partial_result).unwrap_or_default(),
                })
                .await;
                pc.fetch_sub(1, Ordering::SeqCst);
            });
        }));

    let result = match (tool.execute)(
        tool_call.id.clone(),
        args.clone(),
        signal.clone(),
        on_update,
    )
    .await
    {
        Ok(result) => ExecutedToolCallOutcome {
            result,
            is_error: false,
        },
        Err(error) => match error.downcast::<ToolExecutionError>() {
            Ok(failure) => ExecutedToolCallOutcome {
                result: failure.result,
                is_error: true,
            },
            Err(error) => ExecutedToolCallOutcome {
                result: create_error_tool_result(&error.to_string()),
                is_error: true,
            },
        },
    };

    // Stop accepting updates after tool execution completes (matches TS)
    accepting_updates.store(false, Ordering::SeqCst);

    // Wait for any pending update events to complete (matches TS `await Promise.all(updateEvents)`)
    while pending_count.load(Ordering::SeqCst) > 0 {
        tokio::task::yield_now().await;
    }

    result
}

async fn finalize_executed_tool_call(
    current_context: &Arc<AgentContext>,
    assistant_message: &AgentMessage,
    tool_call: &AgentToolCall,
    args: &serde_json::Value,
    executed: ExecutedToolCallOutcome,
    after_tool_call: &Option<AfterToolCallFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
) -> FinalizedToolCallOutcome {
    let mut result = executed.result;
    let mut is_error = executed.is_error;

    if let Some(after_fn) = after_tool_call {
        let ctx = AfterToolCallContext {
            assistant_message: assistant_message.clone(),
            tool_call: tool_call.clone(),
            args: args.clone(),
            result: result.clone(),
            is_error,
            context: Arc::clone(current_context),
        };
        if let Some(after_result) = after_fn(ctx, signal.clone()).await {
            let content_replaced = after_result.content.is_some();
            if let Some(content) = after_result.content {
                result.content = content;
            }
            if let Some(details) = after_result.details {
                result.details = details;
            }
            if let Some(err) = after_result.is_error {
                is_error = err;
            }
            if let Some(terminate) = after_result.terminate {
                result.terminate = Some(terminate);
            }
            if let Some(usage) = after_result.usage {
                result.usage = Some(usage);
            }
            // TS: replacing `content` without new structured content
            // invalidates the old structured result.
            if let Some(structured) = after_result.structured_content {
                result.structured_content = Some(structured);
            } else if content_replaced {
                result.structured_content = None;
            }
        }
    }

    FinalizedToolCallOutcome {
        tool_call: tool_call.clone(),
        result,
        is_error,
    }
}

fn create_tool_result_message(finalized: &FinalizedToolCallOutcome) -> AgentMessage {
    // Normalize null content to empty array, matching TS behavior:
    // "Untyped tools (JS extensions) can return results without content; normalize
    //  so the null never enters session history or provider payloads."
    let content = if finalized.result.content.is_empty() {
        Vec::new()
    } else {
        finalized.result.content.clone()
    };
    AgentMessage::ToolResult {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        content,
        details: finalized.result.details.clone(),
        is_error: finalized.is_error,
        usage: finalized.result.usage.clone(),
        timestamp: chrono::Utc::now().timestamp_millis(),
    }
}

async fn execute_tool_calls_sequential(
    current_context: &Arc<AgentContext>,
    assistant_message: &AgentMessage,
    tool_calls: &[AgentToolCall],
    before_tool_call: &Option<BeforeToolCallFn>,
    after_tool_call: &Option<AfterToolCallFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let mut finalized_calls: Vec<FinalizedToolCallOutcome> = Vec::new();
    let mut messages: Vec<AgentMessage> = Vec::new();

    for tool_call in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        })
        .await;

        let preparation = prepare_tool_call(
            current_context,
            assistant_message,
            tool_call,
            before_tool_call,
            signal,
        )
        .await;

        let finalized = match preparation {
            PreparedOrImmediate::Immediate { result, is_error } => FinalizedToolCallOutcome {
                tool_call: tool_call.clone(),
                result,
                is_error,
            },
            PreparedOrImmediate::Prepared {
                tool,
                tool_call: tc,
                args,
            } => {
                let executed = execute_prepared_tool_call(&tool, &tc, &args, signal, emit).await;
                finalize_executed_tool_call(
                    current_context,
                    assistant_message,
                    &tc,
                    &args,
                    executed,
                    after_tool_call,
                    signal,
                )
                .await
            }
        };

        emit(AgentEvent::ToolExecutionEnd {
            tool_call_id: finalized.tool_call.id.clone(),
            tool_name: finalized.tool_call.name.clone(),
            result: serde_json::to_value(&finalized.result).unwrap_or_default(),
            is_error: finalized.is_error,
        })
        .await;

        let tool_result_message = create_tool_result_message(&finalized);
        emit(AgentEvent::MessageStart {
            message: Arc::new(tool_result_message.clone()),
        })
        .await;
        emit(AgentEvent::MessageEnd {
            message: tool_result_message.clone(),
        })
        .await;

        finalized_calls.push(finalized);
        messages.push(tool_result_message);

        if is_aborted(signal) {
            break;
        }
    }

    ExecutedToolCallBatch {
        messages,
        terminate: should_terminate_tool_batch(&finalized_calls),
    }
}

async fn execute_tool_calls_parallel(
    current_context: &Arc<AgentContext>,
    assistant_message: &AgentMessage,
    tool_calls: &[AgentToolCall],
    before_tool_call: &Option<BeforeToolCallFn>,
    after_tool_call: &Option<AfterToolCallFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
) -> ExecutedToolCallBatch {
    /// A prepared call that has not started yet (TS `finalizedCalls` thunk).
    type PreparedFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = FinalizedToolCallOutcome> + Send>>;

    enum FinalizedEntry {
        Done(Box<FinalizedToolCallOutcome>),
        Lazy(PreparedFuture),
    }

    let mut entries: Vec<FinalizedEntry> = Vec::new();

    for tool_call in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        })
        .await;

        let preparation = prepare_tool_call(
            current_context,
            assistant_message,
            tool_call,
            before_tool_call,
            signal,
        )
        .await;

        match preparation {
            PreparedOrImmediate::Immediate { result, is_error } => {
                let finalized = FinalizedToolCallOutcome {
                    tool_call: tool_call.clone(),
                    result,
                    is_error,
                };
                emit(AgentEvent::ToolExecutionEnd {
                    tool_call_id: finalized.tool_call.id.clone(),
                    tool_name: finalized.tool_call.name.clone(),
                    result: serde_json::to_value(&finalized.result).unwrap_or_default(),
                    is_error: finalized.is_error,
                })
                .await;
                entries.push(FinalizedEntry::Done(Box::new(finalized)));
            }
            PreparedOrImmediate::Prepared {
                tool,
                tool_call: tc,
                args,
            } => {
                let tool = tool.clone();
                let ctx = current_context.clone();
                let msg = assistant_message.clone();
                let after_fn = after_tool_call.clone();
                let sig = signal.clone();
                let emit_c = emit.clone();

                let fut = Box::pin(async move {
                    // A call that was prepared before the abort must not start
                    // afterwards (TS `executeToolCallsParallel`).
                    if is_aborted(&sig) {
                        return FinalizedToolCallOutcome {
                            tool_call: tc.clone(),
                            result: create_error_tool_result("Operation aborted"),
                            is_error: true,
                        };
                    }
                    let executed =
                        execute_prepared_tool_call(&tool, &tc, &args, &sig, &emit_c).await;
                    let finalized = finalize_executed_tool_call(
                        &ctx, &msg, &tc, &args, executed, &after_fn, &sig,
                    )
                    .await;
                    // TS emits `tool_execution_end` inside each thunk, so the
                    // order follows completion, not the call order.
                    emit_c(AgentEvent::ToolExecutionEnd {
                        tool_call_id: finalized.tool_call.id.clone(),
                        tool_name: finalized.tool_call.name.clone(),
                        result: serde_json::to_value(&finalized.result).unwrap_or_default(),
                        is_error: finalized.is_error,
                    })
                    .await;
                    finalized
                });

                entries.push(FinalizedEntry::Lazy(fut));
            }
        }

        if is_aborted(signal) {
            break;
        }
    }

    // Run every prepared call concurrently (TS
    // `await Promise.all(finalizedCalls.map((entry) => entry()))`): the futures
    // above have not been polled yet, so joining them all starts them together.
    let mut slots: Vec<Option<FinalizedToolCallOutcome>> = Vec::with_capacity(entries.len());
    let mut pending: Vec<(usize, PreparedFuture)> = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        slots.push(None);
        match entry {
            FinalizedEntry::Done(f) => slots[index] = Some(*f),
            FinalizedEntry::Lazy(fut) => pending.push((index, fut)),
        }
    }
    if !pending.is_empty() {
        let started: Vec<_> = pending
            .into_iter()
            .map(|(index, fut)| async move { (index, fut.await) })
            .collect();
        for (index, finalized) in futures::future::join_all(started).await {
            slots[index] = Some(finalized);
        }
    }
    let ordered_finalized: Vec<FinalizedToolCallOutcome> = slots.into_iter().flatten().collect();

    let mut messages: Vec<AgentMessage> = Vec::new();
    for finalized in &ordered_finalized {
        let tool_result_message = create_tool_result_message(finalized);
        emit(AgentEvent::MessageStart {
            message: Arc::new(tool_result_message.clone()),
        })
        .await;
        emit(AgentEvent::MessageEnd {
            message: tool_result_message.clone(),
        })
        .await;
        messages.push(tool_result_message);
    }

    ExecutedToolCallBatch {
        messages,
        terminate: should_terminate_tool_batch(&ordered_finalized),
    }
}

/// Fail all tool calls from an assistant message that was truncated by the
/// output token limit. Streamed tool-call arguments are finalized with a
/// best-effort JSON salvage parser, so a truncated message can yield tool calls
/// whose arguments parse and validate but are silently incomplete. None of them
/// are safe to execute; report each as an error so the model can re-issue them.
/// Matches TS `failToolCallsFromTruncatedMessage()`.
async fn fail_tool_calls_from_truncated_message(
    tool_calls: &[AgentToolCall],
    emit: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let mut messages: Vec<AgentMessage> = Vec::new();
    for tool_call in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        })
        .await;
        let finalized = FinalizedToolCallOutcome {
            tool_call: tool_call.clone(),
            result: create_error_tool_result(&format!(
                "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                tool_call.name
            )),
            is_error: true,
        };
        emit(AgentEvent::ToolExecutionEnd {
            tool_call_id: finalized.tool_call.id.clone(),
            tool_name: finalized.tool_call.name.clone(),
            result: serde_json::to_value(&finalized.result).unwrap_or_default(),
            is_error: finalized.is_error,
        })
        .await;
        let tool_result_message = create_tool_result_message(&finalized);
        emit(AgentEvent::MessageStart {
            message: Arc::new(tool_result_message.clone()),
        })
        .await;
        emit(AgentEvent::MessageEnd {
            message: tool_result_message.clone(),
        })
        .await;
        messages.push(tool_result_message);
    }
    ExecutedToolCallBatch {
        messages,
        terminate: false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_tool_calls(
    current_context: &Arc<AgentContext>,
    assistant_message: &AgentMessage,
    tool_calls: &[AgentToolCall],
    tool_execution: ToolExecutionMode,
    before_tool_call: &Option<BeforeToolCallFn>,
    after_tool_call: &Option<AfterToolCallFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let has_sequential = tool_calls.iter().any(|tc| {
        current_context
            .tools
            .as_ref()
            .and_then(|tools| tools.iter().find(|t| t.name == tc.name))
            .and_then(|t| t.execution_mode)
            == Some(ToolExecutionMode::Sequential)
    });

    if tool_execution == ToolExecutionMode::Sequential || has_sequential {
        execute_tool_calls_sequential(
            current_context,
            assistant_message,
            tool_calls,
            before_tool_call,
            after_tool_call,
            signal,
            emit,
        )
        .await
    } else {
        execute_tool_calls_parallel(
            current_context,
            assistant_message,
            tool_calls,
            before_tool_call,
            after_tool_call,
            signal,
            emit,
        )
        .await
    }
}

fn extract_tool_calls(message: &AgentMessage) -> Vec<AgentToolCall> {
    match message {
        AgentMessage::Assistant { content, .. } => content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => Some(AgentToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Merge a terminal error payload with the last streamed partial.
///
/// TS providers normally emit their accumulated output on transport errors,
/// but some Rust wrappers synthesize an empty payload or one that carries only
/// a tool call. Prefer the partial when it is a strict extension of the
/// terminal payload, otherwise append terminal blocks missing from the partial.
/// This preserves block order and avoids dropping same-category content.
fn merge_terminal_error_with_partial(
    terminal: &[ContentBlock],
    partial: &[ContentBlock],
) -> Vec<ContentBlock> {
    let terminal = terminal
        .iter()
        .filter(|block| !matches!(block, ContentBlock::Text { text, .. } if text.is_empty()))
        .cloned()
        .collect::<Vec<_>>();
    let partial = partial
        .iter()
        .filter(|block| !matches!(block, ContentBlock::Text { text, .. } if text.is_empty()))
        .cloned()
        .collect::<Vec<_>>();

    if partial.starts_with(&terminal) {
        return partial;
    }
    let mut merged = partial;
    for block in terminal {
        if !merged.contains(&block) {
            merged.push(block);
        }
    }
    merged
}

#[allow(clippy::too_many_arguments)]
async fn stream_assistant_response(
    context: &mut AgentContext,
    model: &Model,
    thinking_level: Option<ThinkingLevel>,
    stream_fn: &StreamFn,
    stream_options: &StreamFnOptions,
    convert_to_llm: &ConvertToLlmFn,
    transform_context: &Option<TransformContextFn>,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
) -> Result<AssistantMessage, Box<dyn std::error::Error + Send + Sync>> {
    // Only clone the transcript when a transform hook actually needs an owned
    // copy; otherwise convert directly from the current context (TS
    // `streamAssistantResponse` reads `context.messages` by reference).
    let mut llm_messages = if let Some(transform) = transform_context {
        let messages = transform(context.messages.clone(), signal.clone()).await;
        convert_to_llm(&messages)
    } else {
        convert_to_llm(&context.messages)
    };
    // The request is built from the transcript (P1-7): ensure a leading system
    // message carries the prompt/tools. `run_agent_loop` already materializes
    // one; direct callers may pass the shorthand instead.
    if !matches!(
        llm_messages.first(),
        Some(crate::pi_ai_types::Message::System { .. })
    ) {
        let declarations = tool_declarations(context.tools.as_deref());
        if !context.system_prompt.is_empty() || !declarations.is_empty() {
            llm_messages.insert(
                0,
                crate::pi_ai_types::Message::System {
                    content: crate::pi_ai_types::SystemContent::Text(context.system_prompt.clone()),
                    sections: None,
                    tools_added: if declarations.is_empty() {
                        None
                    } else {
                        Some(declarations)
                    },
                    tools_removed: None,
                    timestamp: 0,
                },
            );
        }
    }

    let pi_context = crate::pi_ai_types::Context {
        system_prompt: None,
        messages: llm_messages,
        tools: None,
    };

    let stream = stream_fn(
        model.clone(),
        pi_context,
        thinking_level,
        stream_options.clone(),
    )
    .await?;

    let mut partial_message: Option<Arc<AssistantMessage>> = None;
    let mut added_partial = false;

    let mut stream = Box::pin(stream);

    use futures::StreamExt;
    while let Some(event) = stream.next().await {
        match &event {
            AssistantMessageEvent::Start { partial } => {
                partial_message = Some(partial.clone());
                added_partial = true;
                // The placeholder isn't visible to anyone until the stream ends;
                // push the final message once in Done/Error instead of cloning
                // the partial into `context.messages` on every delta.
                emit(AgentEvent::MessageStart {
                    message: Arc::new(agent_message_from_assistant(partial)),
                })
                .await;
            }
            AssistantMessageEvent::TextStart { partial, .. }
            | AssistantMessageEvent::TextDelta { partial, .. }
            | AssistantMessageEvent::TextEnd { partial, .. }
            | AssistantMessageEvent::ThinkingStart { partial, .. }
            | AssistantMessageEvent::ThinkingDelta { partial, .. }
            | AssistantMessageEvent::ThinkingEnd { partial, .. }
            | AssistantMessageEvent::ToolCallStart { partial, .. }
            | AssistantMessageEvent::ToolCallDelta { partial, .. }
            | AssistantMessageEvent::ToolCallEnd { partial, .. } => {
                if partial_message.is_some() {
                    partial_message = Some(partial.clone());
                    emit(AgentEvent::MessageUpdate {
                        message: Arc::new(agent_message_from_assistant(partial)),
                        assistant_message_event: event,
                    })
                    .await;
                }
            }
            AssistantMessageEvent::Done { message, .. }
            | AssistantMessageEvent::Error { error: message, .. } => {
                let mut final_message = message.clone();
                // TS providers emit their accumulated `output` on a transport
                // failure. Some Rust provider wrappers synthesize an empty
                // error message instead; retain the last streamed partial so
                // the error does not erase already-visible content (and the
                // persisted transcript matches TS).
                if let AssistantMessageEvent::Error { error, .. } = &event {
                    if let Some(partial) = partial_message.as_ref() {
                        final_message.content =
                            merge_terminal_error_with_partial(&error.content, &partial.content);
                        if final_message.usage == Usage::default() {
                            final_message.usage = partial.usage.clone();
                        }
                        if final_message.response_id.is_none() {
                            final_message.response_id = partial.response_id.clone();
                        }
                        if final_message.response_model.is_none() {
                            final_message.response_model = partial.response_model.clone();
                        }
                        if final_message.diagnostics.is_none() {
                            final_message.diagnostics = partial.diagnostics.clone();
                        }
                        if final_message.timestamp == 0 {
                            final_message.timestamp = partial.timestamp;
                        }
                    }
                }
                let final_agent = agent_message_from_assistant(&final_message);
                context.messages.push(final_agent.clone());
                if !added_partial {
                    emit(AgentEvent::MessageStart {
                        message: Arc::new(final_agent.clone()),
                    })
                    .await;
                }
                emit(AgentEvent::MessageEnd {
                    message: final_agent,
                })
                .await;
                return Ok(final_message);
            }
        }
    }

    let final_msg = partial_message
        .map(|partial| (*partial).clone())
        .unwrap_or_else(|| AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("Stream ended without done/error event".to_string()),
            raw_stop_reason: None,
            end_turn: None,
            timestamp: chrono::Utc::now().timestamp_millis(),

            deferred: None,
        });

    let final_agent = agent_message_from_assistant(&final_msg);
    context.messages.push(final_agent.clone());
    if !added_partial {
        emit(AgentEvent::MessageStart {
            message: Arc::new(final_agent.clone()),
        })
        .await;
    }
    emit(AgentEvent::MessageEnd {
        message: final_agent,
    })
    .await;

    Ok(final_msg)
}

fn agent_message_from_assistant(msg: &AssistantMessage) -> AgentMessage {
    AgentMessage::Assistant {
        content: msg.content.clone(),
        api: msg.api.clone(),
        provider: msg.provider.clone(),
        model: msg.model.clone(),
        usage: msg.usage.clone(),
        stop_reason: Some(msg.stop_reason.clone()),
        error_message: msg.error_message.clone(),
        timestamp: msg.timestamp,
    }
}

#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct AgentLoopConfig {
    pub model: Model,
    pub reasoning: Option<ThinkingLevel>,
    pub api_key: Option<String>,
    pub session_id: Option<String>,
    pub thinking_budgets: Option<crate::pi_ai_types::ThinkingBudgets>,
    pub transport: Option<String>,
    pub max_retry_delay_ms: Option<u64>,
    /// Pass-through of `SimpleStreamOptions` fields (match TS
    /// `AgentLoopConfig extends SimpleStreamOptions`).
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub websocket_connect_timeout_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub cache_retention: Option<crate::pi_ai_types::CacheRetention>,
    pub tool_choice: Option<crate::pi_ai_types::ToolChoice>,
    pub service_tier: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub tool_execution: ToolExecutionMode,
    pub convert_to_llm: ConvertToLlmFn,
    pub transform_context: Option<TransformContextFn>,
    pub get_api_key: Option<crate::types::GetApiKeyFn>,
    pub get_steering_messages: Option<GetSteeringMessagesFn>,
    pub get_follow_up_messages: Option<GetFollowUpMessagesFn>,
    pub finish_turn: Option<FinishTurnFn>,
    pub prepare_request: Option<PrepareRequestFn>,
    pub prepare_next_turn: Option<PrepareNextTurnFn>,
    pub before_tool_call: Option<BeforeToolCallFn>,
    pub after_tool_call: Option<AfterToolCallFn>,
    pub on_payload: Option<
        Arc<
            dyn Fn(
                    serde_json::Value,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Option<serde_json::Value>> + Send>,
                > + Send
                + Sync,
        >,
    >,
    pub on_headers: Option<
        Arc<
            dyn Fn(
                    std::collections::HashMap<String, String>,
                ) -> std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = std::collections::HashMap<String, String>>
                            + Send,
                    >,
                > + Send
                + Sync,
        >,
    >,
    pub on_provider_response:
        Option<Arc<dyn Fn(u16, std::collections::HashMap<String, String>) + Send + Sync>>,
}

/// Replay system-message tool deltas over `AgentMessage`s without a JSON
/// round-trip (match `utils::transcript::getCurrentTools`).
fn current_tools_from_agent_messages<'a>(
    messages: impl Iterator<Item = &'a AgentMessage>,
) -> Vec<crate::pi_ai_types::Tool> {
    let mut order: Vec<String> = Vec::new();
    let mut by_name: std::collections::HashMap<String, crate::pi_ai_types::Tool> =
        std::collections::HashMap::new();
    for message in messages {
        let AgentMessage::System {
            tools_added,
            tools_removed,
            ..
        } = message
        else {
            continue;
        };
        if let Some(removed) = tools_removed {
            for r in removed {
                by_name.remove(&r.name);
                order.retain(|n| n != &r.name);
            }
        }
        if let Some(added) = tools_added {
            for tool in added {
                let name = tool.name.clone();
                if !by_name.contains_key(&name) {
                    order.push(name.clone());
                }
                by_name.insert(name, tool.clone());
            }
        }
    }
    order
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect()
}

/// Declare tool-loadout changes to the model (TS `declareToolChanges`).
///
/// `executable_tools` is what the runtime can execute; the transcript's system
/// messages declare what the model may call. The delta becomes a system
/// message's `toolsAdded`/`toolsRemoved`. When the pending messages already
/// contain a system message, its tool fields are treated as intent and replaced
/// with the delta between the committed transcript and the executable set.
/// Otherwise a new system message is inserted before the first non-system
/// pending message.
pub fn declare_tool_changes(
    context_messages: &[AgentMessage],
    executable_tools: &[crate::pi_ai_types::Tool],
    pending: &[AgentMessage],
) -> Vec<AgentMessage> {
    let system_index = pending
        .iter()
        .rposition(|m| matches!(m, AgentMessage::System { .. }));
    let baseline: Vec<AgentMessage> = match system_index {
        Some(idx) => pending
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if i == idx {
                    with_tool_changes(m, &[], &[])
                } else {
                    m.clone()
                }
            })
            .collect(),
        None => pending.to_vec(),
    };

    let current_tools =
        current_tools_from_agent_messages(context_messages.iter().chain(baseline.iter()));
    let (added, removed) =
        crate::pi_ai_types::get_tool_state_changes(&current_tools, executable_tools);
    let unchanged = added.is_empty() && removed.is_empty();

    if let Some(idx) = system_index {
        let (has_added, has_removed) = match &pending[idx] {
            AgentMessage::System {
                tools_added,
                tools_removed,
                ..
            } => (tools_added.is_some(), tools_removed.is_some()),
            _ => (false, false),
        };
        if unchanged && !has_added && !has_removed {
            return pending.to_vec();
        }
        return baseline
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if i == idx {
                    with_tool_changes(m, &added, &removed)
                } else {
                    m.clone()
                }
            })
            .collect();
    }
    if unchanged {
        return pending.to_vec();
    }
    let update = new_tool_change_system(&added, &removed);
    let insert = pending
        .iter()
        .position(|m| !matches!(m, AgentMessage::System { .. }))
        .unwrap_or(pending.len());
    let mut out = pending.to_vec();
    out.insert(insert, update);
    out
}

fn with_tool_changes(
    message: &AgentMessage,
    added: &[crate::pi_ai_types::Tool],
    removed: &[crate::pi_ai_types::ToolReference],
) -> AgentMessage {
    match message {
        AgentMessage::System {
            content,
            sections,
            timestamp,
            ..
        } => AgentMessage::System {
            content: content.clone(),
            sections: sections.clone(),
            tools_added: if added.is_empty() {
                None
            } else {
                Some(added.to_vec())
            },
            tools_removed: if removed.is_empty() {
                None
            } else {
                Some(removed.to_vec())
            },
            timestamp: *timestamp,
        },
        other => other.clone(),
    }
}

fn new_tool_change_system(
    added: &[crate::pi_ai_types::Tool],
    removed: &[crate::pi_ai_types::ToolReference],
) -> AgentMessage {
    AgentMessage::System {
        content: crate::pi_ai_types::SystemContent::Text(String::new()),
        sections: None,
        tools_added: if added.is_empty() {
            None
        } else {
            Some(added.to_vec())
        },
        tools_removed: if removed.is_empty() {
            None
        } else {
            Some(removed.to_vec())
        },
        timestamp: chrono::Utc::now().timestamp_millis(),
    }
}

/// Build model-visible tool declarations from the executable tool set.
fn tool_declarations(
    tools: Option<&[Arc<crate::types::DynTool>]>,
) -> Vec<crate::pi_ai_types::Tool> {
    tools
        .map(|tools| {
            tools
                .iter()
                .map(|t| crate::pi_ai_types::Tool {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.parameters_schema.clone(),
                    constrained_sampling: t.constrained_sampling.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Materialize the base prompt/tools as a leading transcript system message
/// (TS `createInitialSystemMessage`). Returns `None` when both are empty.
fn initial_system_message(
    system_prompt: &str,
    declarations: &[crate::pi_ai_types::Tool],
) -> Option<AgentMessage> {
    if system_prompt.is_empty() && declarations.is_empty() {
        return None;
    }
    Some(AgentMessage::System {
        content: crate::pi_ai_types::SystemContent::Text(system_prompt.to_string()),
        sections: None,
        tools_added: if declarations.is_empty() {
            None
        } else {
            Some(declarations.to_vec())
        },
        tools_removed: None,
        timestamp: 0,
    })
}

pub async fn run_agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: &AgentLoopConfig,
    emit: &AgentEventSink,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    stream_fn: &StreamFn,
) -> Result<Vec<AgentMessage>, Box<dyn std::error::Error + Send + Sync>> {
    let declarations = tool_declarations(context.tools.as_deref());
    // Materialize the base prompt/tools into the transcript (P1-7) so the
    // request is built from transcript system messages, not a side channel.
    let AgentContext {
        system_prompt,
        messages: mut base_messages,
        tools,
    } = context;
    if !matches!(base_messages.first(), Some(AgentMessage::System { .. })) {
        if let Some(initial) = initial_system_message(&system_prompt, &declarations) {
            base_messages.insert(0, initial);
        }
    }
    let initial_messages = declare_tool_changes(&base_messages, &declarations, &prompts);
    let mut new_messages: Vec<AgentMessage> = initial_messages.clone();

    emit(AgentEvent::AgentStart).await;
    emit(AgentEvent::TurnStart).await;

    for message in &initial_messages {
        emit(AgentEvent::MessageStart {
            message: Arc::new(message.clone()),
        })
        .await;
        emit(AgentEvent::MessageEnd {
            message: message.clone(),
        })
        .await;
    }
    base_messages.extend(initial_messages);
    let current_context = AgentContext {
        system_prompt,
        messages: base_messages,
        tools,
    };

    run_loop(
        current_context,
        &mut new_messages,
        config,
        signal,
        emit,
        stream_fn,
    )
    .await?;

    Ok(new_messages)
}

pub async fn run_agent_loop_continue(
    context: AgentContext,
    config: &AgentLoopConfig,
    emit: &AgentEventSink,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    stream_fn: &StreamFn,
) -> Result<Vec<AgentMessage>, Box<dyn std::error::Error + Send + Sync>> {
    if context.messages.is_empty() {
        return Err("Cannot continue: no messages in context".into());
    }
    if context.messages.last().map(|m| m.role()) == Some("assistant") {
        return Err("Cannot continue from message role: assistant".into());
    }

    let mut current_context = context;
    // Materialize the base prompt/tools into the transcript (P1-7).
    if !matches!(
        current_context.messages.first(),
        Some(AgentMessage::System { .. })
    ) {
        let declarations = tool_declarations(current_context.tools.as_deref());
        if let Some(initial) = initial_system_message(&current_context.system_prompt, &declarations)
        {
            current_context.messages.insert(0, initial);
        }
    }
    let mut new_messages: Vec<AgentMessage> = Vec::new();

    emit(AgentEvent::AgentStart).await;
    emit(AgentEvent::TurnStart).await;

    run_loop(
        current_context,
        &mut new_messages,
        config,
        signal,
        emit,
        stream_fn,
    )
    .await?;

    Ok(new_messages)
}

/// Wrapper that spawns `run_agent_loop` in the background and returns a stream of `AgentEvent`s.
/// The stream ends with `AgentEvent::AgentEnd` which contains the final messages.
pub fn agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    signal: Option<tokio::sync::watch::Receiver<bool>>,
    stream_fn: StreamFn,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();

    tokio::spawn(async move {
        let emit: AgentEventSink = Arc::new({
            let tx = tx.clone();
            move |event| {
                let _ = tx.send(event);
                Box::pin(async {}) as Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            }
        });

        let _ = run_agent_loop(prompts, context, &config, &emit, &signal, &stream_fn).await;
    });

    Box::pin(UnboundedReceiverStream::new(rx))
}

/// Wrapper that spawns `run_agent_loop_continue` in the background and returns a stream of `AgentEvent`s.
/// The stream ends with `AgentEvent::AgentEnd` which contains the final messages.
///
/// # Panics
/// Panics if `context.messages` is empty or the last message has role "assistant" —
/// matching the TypeScript `agentLoopContinue` behavior.
pub fn agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    signal: Option<tokio::sync::watch::Receiver<bool>>,
    stream_fn: StreamFn,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send>> {
    assert!(
        !context.messages.is_empty(),
        "Cannot continue: no messages in context"
    );
    assert_ne!(
        context.messages.last().map(|m| m.role()),
        Some("assistant"),
        "Cannot continue from message role: assistant"
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();

    tokio::spawn(async move {
        let emit: AgentEventSink = Arc::new({
            let tx = tx.clone();
            move |event| {
                let _ = tx.send(event);
                Box::pin(async {}) as Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            }
        });

        let _ = run_agent_loop_continue(context, &config, &emit, &signal, &stream_fn).await;
    });

    Box::pin(UnboundedReceiverStream::new(rx))
}

/// Apply a `prepareRequest` update to the loop runtime state (TS inline logic):
/// a returned thinking level of `off` clears `reasoning`.
fn apply_request_update(
    update: AgentRequestUpdate,
    current_context: &mut Arc<AgentContext>,
    config_model: &mut Model,
    config_reasoning: &mut Option<ThinkingLevel>,
) {
    if let Some(ctx) = update.context {
        *current_context = Arc::new(ctx);
    }
    if let Some(model) = update.model {
        *config_model = model;
    }
    if let Some(level) = update.thinking_level {
        *config_reasoning = if level == crate::pi_ai_types::THINKING_OFF {
            None
        } else {
            Some(level)
        };
    }
}

async fn run_loop(
    current_context: AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    initial_config: &AgentLoopConfig,
    signal: &Option<tokio::sync::watch::Receiver<bool>>,
    emit: &AgentEventSink,
    stream_fn: &StreamFn,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut current_context = Arc::new(current_context);
    let mut config_model = initial_config.model.clone();
    let mut config_reasoning = initial_config.reasoning.clone();
    let mut explicit_continuation = false;
    // Set once a turn finished; the next iteration's preparation consumes it, so
    // `prepareNextTurn` only runs when another turn actually starts (TS #6879).
    let mut last_completed_turn: Option<AgentTurnContext> = None;
    let mut has_completed_turn = false;

    let mut pending_messages: Vec<AgentMessage> =
        if let Some(get_steering) = &initial_config.get_steering_messages {
            get_steering().await
        } else {
            Vec::new()
        };

    loop {
        let mut has_more_tool_calls = true;

        while has_more_tool_calls || !pending_messages.is_empty() {
            let mut prepared_messages: Vec<AgentMessage> = Vec::new();
            if has_completed_turn {
                // Preparation may replace the context, add messages for the next
                // request, or retarget the model/thinking level (TS
                // `prepareNextTurn`).
                if let Some(prepare_next_turn) = &initial_config.prepare_next_turn {
                    let completed_turn = last_completed_turn.take();
                    if let Some(completed_turn) = completed_turn {
                        if let Some(update) =
                            prepare_next_turn(completed_turn, signal.clone()).await
                        {
                            if let Some(ctx) = update.context {
                                current_context = Arc::new(ctx);
                            }
                            if let Some(system_prompt) = update.system_prompt {
                                Arc::make_mut(&mut current_context).system_prompt = system_prompt;
                            }
                            if let Some(tools) = update.tools {
                                Arc::make_mut(&mut current_context).tools = Some(tools);
                            }
                            prepared_messages = update.messages.unwrap_or_default();
                            if let Some(m) = update.model {
                                config_model = m;
                            }
                            if let Some(tl) = update.thinking_level {
                                // v0.87.1 maps `"off"` to `undefined` (no
                                // reasoning parameter) rather than forwarding it.
                                config_reasoning = if tl == "off" { None } else { Some(tl) };
                            }
                        }
                    }
                }
                // Preparation can be long-running (for example, compaction). Pick
                // up steering queued while it ran; only poll again when the
                // earlier poll returned nothing, otherwise one-at-a-time mode
                // would deliver two messages in this turn.
                if pending_messages.is_empty() {
                    pending_messages =
                        if let Some(get_steering) = &initial_config.get_steering_messages {
                            get_steering().await
                        } else {
                            Vec::new()
                        };
                }
                emit(AgentEvent::TurnStart).await;
            }

            // Declare any tool-loadout change before the next provider request,
            // over the prepared and queued messages together. The call is
            // unconditional: a changed loadout is announced even with nothing to
            // append (TS `declareToolChanges(currentContext, [...prepared, ...pending])`).
            {
                let mut queued = prepared_messages;
                queued.append(&mut pending_messages);
                let declarations = tool_declarations(current_context.tools.as_deref());
                let declared =
                    declare_tool_changes(&current_context.messages, &declarations, &queued);
                for message in declared {
                    emit(AgentEvent::MessageStart {
                        message: Arc::new(message.clone()),
                    })
                    .await;
                    emit(AgentEvent::MessageEnd {
                        message: message.clone(),
                    })
                    .await;
                    Arc::make_mut(&mut current_context)
                        .messages
                        .push(message.clone());
                    new_messages.push(message);
                }
            }

            // TS `prepareRequest`: runs before every provider request, including
            // the first. The returned context/model/thinking level replace the
            // runtime values for this and later requests in the run.
            if let Some(prepare_request) = &initial_config.prepare_request {
                let request_update = prepare_request(
                    PrepareRequestContext {
                        context: Arc::clone(&current_context),
                        model: config_model.clone(),
                        thinking_level: config_reasoning
                            .clone()
                            .unwrap_or_else(|| crate::pi_ai_types::THINKING_OFF.to_string()),
                    },
                    signal.clone(),
                )
                .await;
                if let Some(update) = request_update {
                    apply_request_update(
                        update,
                        &mut current_context,
                        &mut config_model,
                        &mut config_reasoning,
                    );
                }
            }

            let resolved_api_key = if let Some(get_api_key) = &initial_config.get_api_key {
                get_api_key(config_model.provider.clone()).await
            } else {
                None
            }
            .or_else(|| initial_config.api_key.clone());

            let stream_options = StreamFnOptions {
                api_key: resolved_api_key,
                session_id: initial_config.session_id.clone(),
                thinking_budgets: initial_config.thinking_budgets.clone(),
                transport: initial_config.transport.clone(),
                max_retry_delay_ms: initial_config.max_retry_delay_ms,
                signal: signal.clone(),
                temperature: initial_config.temperature,
                max_tokens: initial_config.max_tokens,
                timeout_ms: initial_config.timeout_ms,
                websocket_connect_timeout_ms: initial_config.websocket_connect_timeout_ms,
                max_retries: initial_config.max_retries,
                cache_retention: initial_config.cache_retention.clone(),
                tool_choice: initial_config.tool_choice.clone(),
                service_tier: initial_config.service_tier.clone(),
                metadata: initial_config.metadata.clone(),
                on_payload: initial_config.on_payload.clone(),
                on_headers: initial_config.on_headers.clone(),
                on_provider_response: initial_config.on_provider_response.clone(),
                ..Default::default()
            };

            let message = stream_assistant_response(
                Arc::make_mut(&mut current_context),
                &config_model,
                config_reasoning.clone(),
                stream_fn,
                &stream_options,
                &initial_config.convert_to_llm,
                &initial_config.transform_context,
                signal,
                emit,
            )
            .await?;

            let agent_msg = agent_message_from_assistant(&message);
            new_messages.push(agent_msg.clone());

            let stop_reason = message.stop_reason.clone();
            match stop_reason {
                StopReason::Error | StopReason::Aborted => {
                    // TS: finishTurn also runs for hard exits, but its decision is
                    // ignored (error/aborted responses remain terminal).
                    if let Some(finish_turn) = &initial_config.finish_turn {
                        let completed_turn = AgentTurnContext {
                            message: agent_msg.clone(),
                            tool_results: Vec::new(),
                            context: Arc::clone(&current_context),
                            new_messages: new_messages.clone(),
                        };
                        let _ = finish_turn(completed_turn, signal.clone()).await;
                    }
                    emit(AgentEvent::TurnEnd {
                        message: agent_msg,
                        tool_results: Vec::new(),
                    })
                    .await;
                    emit(AgentEvent::AgentEnd {
                        messages: new_messages.clone(),
                    })
                    .await;
                    return Ok(());
                }
                _ => {}
            }

            let tool_calls = extract_tool_calls(&agent_msg);
            has_more_tool_calls = !tool_calls.is_empty();

            // When stopReason is "length", the output was cut off by the token limit.
            // Every tool call in the message may carry truncated arguments — fail them
            // all instead of executing potentially borked calls.
            let tool_results = if !tool_calls.is_empty() {
                let batch = if stop_reason == StopReason::Length {
                    fail_tool_calls_from_truncated_message(&tool_calls, emit).await
                } else {
                    execute_tool_calls(
                        &current_context,
                        &agent_msg,
                        &tool_calls,
                        initial_config.tool_execution,
                        &initial_config.before_tool_call,
                        &initial_config.after_tool_call,
                        signal,
                        emit,
                    )
                    .await
                };

                for msg in &batch.messages {
                    Arc::make_mut(&mut current_context)
                        .messages
                        .push(msg.clone());
                    new_messages.push(msg.clone());
                }

                if batch.terminate {
                    // TS: a terminating tool batch stops tool iteration but does
                    // not bypass finishTurn / turn_end.
                    has_more_tool_calls = false;
                }

                batch.messages
            } else {
                Vec::new()
            };

            let need_finish_turn = initial_config.finish_turn.is_some();
            let need_prepare_next_turn = initial_config.prepare_next_turn.is_some();
            let mut completed_turn =
                (need_finish_turn || need_prepare_next_turn).then(|| AgentTurnContext {
                    message: agent_msg.clone(),
                    tool_results: tool_results.clone(),
                    context: Arc::clone(&current_context),
                    new_messages: new_messages.clone(),
                });

            // TS: finishTurn runs after assistant + tool results are finalized,
            // immediately before `turn_end`.
            let decision = if let Some(finish_turn) = &initial_config.finish_turn {
                if need_prepare_next_turn {
                    if let Some(ctx) = completed_turn.as_ref() {
                        finish_turn(ctx.clone(), signal.clone()).await
                    } else {
                        None
                    }
                } else if let Some(ctx) = completed_turn.take() {
                    finish_turn(ctx, signal.clone()).await
                } else {
                    None
                }
            } else {
                None
            };

            emit(AgentEvent::TurnEnd {
                message: agent_msg.clone(),
                tool_results: tool_results.clone(),
            })
            .await;

            if decision == Some(AgentTurnDecision::End) {
                emit(AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                })
                .await;
                return Ok(());
            }

            // Consumed by the next iteration's preparation.
            last_completed_turn = if need_prepare_next_turn {
                completed_turn
            } else {
                None
            };
            has_completed_turn = true;

            explicit_continuation = decision == Some(AgentTurnDecision::Continue);
            pending_messages = if let Some(get_steering) = &initial_config.get_steering_messages {
                get_steering().await
            } else {
                Vec::new()
            };
            // TS: a scheduled tool-result / steering request satisfies the
            // continuation, so it needs no extra context-only turn.
            if has_more_tool_calls || !pending_messages.is_empty() {
                explicit_continuation = false;
            }
        }

        let follow_up_messages = if let Some(get_follow_up) = &initial_config.get_follow_up_messages
        {
            get_follow_up().await
        } else {
            Vec::new()
        };

        if !follow_up_messages.is_empty() {
            // Set as pending so inner loop processes them
            explicit_continuation = false;
            pending_messages = follow_up_messages;
            continue;
        }

        // No natural request was selected, so fulfill the continuation decision
        // with one context-only turn.
        if explicit_continuation {
            explicit_continuation = false;
            continue;
        }

        break;
    }

    emit(AgentEvent::AgentEnd {
        messages: new_messages.clone(),
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::pi_ai_types::{ContentBlock, StopReason, ToolExecutionMode, Usage};
    use crate::types::{
        AfterToolCallFn, AfterToolCallResult, AgentTool, BeforeToolCallFn, BeforeToolCallResult,
        DynTool,
    };
    use std::sync::Arc;

    /// TS 9e05370b2: the prompt/tools become a leading transcript system
    /// message; the provider request carries it in `messages` (no side-channel
    /// `systemPrompt`/`tools`).
    #[tokio::test]
    async fn run_agent_loop_materializes_leading_system_message() {
        let captured: Arc<std::sync::Mutex<Option<crate::pi_ai_types::Context>>> =
            Arc::new(std::sync::Mutex::new(None));
        let cap = captured.clone();
        let stream_fn: StreamFn = Arc::new(move |_model, context, _thinking, _opts| {
            *cap.lock().unwrap() = Some(context);
            done_stream_fn_inner()
        });

        let tool = dummy_agent_tool(
            "sample",
            serde_json::json!({"type": "object"}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::Value::Null,
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let context = AgentContext {
            system_prompt: "You are helpful".into(),
            messages: vec![],
            tools: Some(vec![tool]),
        };

        run_agent_loop(
            vec![user_prompt()],
            context,
            &minimal_loop_config(),
            &dummy_event_sink(),
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        let ctx = captured.lock().unwrap().clone().unwrap();
        assert!(ctx.system_prompt.is_none(), "no side-channel prompt");
        assert!(ctx.tools.is_none(), "no side-channel tools");
        match &ctx.messages[0] {
            crate::pi_ai_types::Message::System {
                content,
                tools_added,
                ..
            } => {
                assert_eq!(
                    content,
                    &crate::pi_ai_types::SystemContent::Text("You are helpful".into())
                );
                assert_eq!(tools_added.as_ref().unwrap()[0].name, "sample");
            }
            other => panic!("expected leading system message, got {other:?}"),
        }
    }

    /// A transport error can arrive after text deltas with an empty error
    /// message (some Rust provider wrappers synthesize one). TS providers
    /// emit their accumulated output, so the last partial content must be
    /// retained in both the transcript and the emitted `MessageEnd`.
    #[tokio::test]
    async fn terminal_error_keeps_last_partial_content() {
        let mut empty_partial = dummy_assistant_message_llm();
        empty_partial.stop_reason = StopReason::Pending;
        let mut text_partial = dummy_assistant_message_llm();
        text_partial.content = vec![ContentBlock::text("partial output")];
        text_partial.stop_reason = StopReason::Pending;
        text_partial.usage.input = 42;
        text_partial.usage.total_tokens = 42;
        let mut error = dummy_assistant_message_llm();
        error.content = vec![];
        error.stop_reason = StopReason::Error;
        error.error_message = Some("connection reset".into());

        let events = vec![
            crate::pi_ai_types::AssistantMessageEvent::Start {
                partial: std::sync::Arc::new(empty_partial),
            },
            crate::pi_ai_types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "partial output".into(),
                partial: std::sync::Arc::new(text_partial),
            },
            crate::pi_ai_types::AssistantMessageEvent::Error {
                reason: StopReason::Error,
                error,
            },
        ];
        let stream_fn: StreamFn = Arc::new(move |_model, _context, _thinking, _opts| {
            let events = events.clone();
            Box::pin(async move {
                Ok(Box::new(futures::stream::iter(events)) as crate::pi_ai_types::StreamResponse)
            })
        });

        let captured = Arc::new(std::sync::Mutex::new(Vec::<AgentEvent>::new()));
        let sink = captured.clone();
        let emit: AgentEventSink = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
            Box::pin(async {})
        });

        let messages = run_agent_loop(
            vec![user_prompt()],
            test_context(),
            &minimal_loop_config(),
            &emit,
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        let (content, stop_reason, error_message) = messages
            .iter()
            .find_map(|message| match message {
                AgentMessage::Assistant {
                    content,
                    stop_reason,
                    error_message,
                    ..
                } => Some((content, stop_reason, error_message)),
                _ => None,
            })
            .expect("assistant message");
        assert_eq!(content, &vec![ContentBlock::text("partial output")]);
        assert_eq!(stop_reason, &Some(StopReason::Error));
        assert_eq!(error_message.as_deref(), Some("connection reset"));

        let usage = messages
            .iter()
            .find_map(|message| match message {
                AgentMessage::Assistant { usage, .. } => Some(usage),
                _ => None,
            })
            .expect("assistant usage");
        assert_eq!(
            usage.input, 42,
            "partial usage survives the synthetic error"
        );

        let events = captured.lock().unwrap();
        let end_content = events.iter().find_map(|event| match event {
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant { content, .. },
            } => Some(content),
            _ => None,
        });
        assert_eq!(
            end_content,
            Some(&vec![ContentBlock::text("partial output")]),
            "MessageEnd must carry the preserved partial content"
        );
    }

    /// A terminal error may contain only a tool call (no text). The merge
    /// must keep text streamed before the failure while retaining the tool
    /// call so the TUI can render the failed tool row.
    #[test]
    fn terminal_error_merge_keeps_partial_text_with_tool_call_payload() {
        let partial = vec![ContentBlock::text("partial output")];
        let terminal = vec![ContentBlock::ToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "echo hi"}),
            thought_signature: None,
            namespace: None,
        }];

        let merged = merge_terminal_error_with_partial(&terminal, &partial);

        assert_eq!(merged.len(), 2);
        assert!(matches!(
            &merged[0],
            ContentBlock::Text { text, .. } if text == "partial output"
        ));
        assert!(matches!(
            &merged[1],
            ContentBlock::ToolCall { id, .. } if id == "call-1"
        ));
    }

    /// Terminal payloads are often a prefix of the streamed partial. The
    /// longer partial must win without dropping later blocks.
    #[test]
    fn terminal_error_merge_prefers_longer_partial_prefix() {
        let partial = vec![ContentBlock::text("A"), ContentBlock::text("B")];
        let terminal = vec![ContentBlock::text("A")];
        assert_eq!(
            merge_terminal_error_with_partial(&terminal, &partial),
            partial
        );
    }

    /// Preserve the partial's content order and append only terminal blocks
    /// that are not already present (e.g. a newly reported failed tool call).
    #[test]
    fn terminal_error_merge_preserves_partial_order() {
        let partial = vec![
            ContentBlock::Thinking {
                thinking: "t".into(),
                thinking_signature: None,
                redacted: None,
            },
            ContentBlock::text("A"),
            ContentBlock::ToolCall {
                id: "call-a".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
                thought_signature: None,
                namespace: None,
            },
        ];
        let terminal = vec![ContentBlock::ToolCall {
            id: "call-b".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            thought_signature: None,
            namespace: None,
        }];

        let merged = merge_terminal_error_with_partial(&terminal, &partial);
        assert_eq!(merged.len(), 4);
        assert!(matches!(&merged[0], ContentBlock::Thinking { .. }));
        assert!(matches!(&merged[1], ContentBlock::Text { text, .. } if text == "A"));
        assert!(matches!(&merged[2], ContentBlock::ToolCall { id, .. } if id == "call-a"));
        assert!(matches!(&merged[3], ContentBlock::ToolCall { id, .. } if id == "call-b"));
    }

    fn dummy_tool_call(id: &str, name: &str, args: serde_json::Value) -> AgentToolCall {
        AgentToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args,
        }
    }

    fn dummy_assistant_message_llm() -> crate::pi_ai_types::AssistantMessage {
        crate::pi_ai_types::AssistantMessage {
            provider_thinking_level: None,
            content: vec![],
            api: "test-api".to_string(),
            provider: "test-provider".to_string(),
            model: "test-model".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 1000,

            deferred: None,
        }
    }

    fn dummy_assistant_message() -> AgentMessage {
        AgentMessage::Assistant {
            content: vec![],
            api: "test-api".to_string(),
            provider: "test-provider".to_string(),
            model: "test-model".to_string(),
            usage: Usage::default(),
            stop_reason: Some(StopReason::Stop),
            error_message: None,
            timestamp: 1000,
        }
    }

    fn dummy_context(tools: Vec<Arc<DynTool>>) -> Arc<AgentContext> {
        Arc::new(AgentContext {
            system_prompt: String::new(),
            messages: vec![],
            tools: Some(tools),
        })
    }

    #[allow(clippy::type_complexity)]
    fn dummy_agent_tool(
        name: &str,
        schema: serde_json::Value,
        prepare: Option<Arc<dyn Fn(&serde_json::Value) -> serde_json::Value + Send + Sync>>,
        execute_result: Result<
            AgentToolResult<serde_json::Value>,
            Box<dyn std::error::Error + Send + Sync>,
        >,
    ) -> Arc<DynTool> {
        let results: Vec<
            Result<AgentToolResult<serde_json::Value>, Box<dyn std::error::Error + Send + Sync>>,
        > = vec![execute_result];
        let exec_results = std::sync::Mutex::new(results);
        Arc::new(AgentTool {
            constrained_sampling: None,
            name: name.to_string(),
            description: String::new(),
            label: name.to_string(),
            prompt_snippet: None,
            prompt_guidelines: None,
            parameters_schema: schema,
            execution_mode: None,
            prepare_arguments: prepare,
            execute: Arc::new(move |_id, _args, _signal, _on_update| {
                let mut guard = exec_results
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let result = guard.remove(0);
                Box::pin(async move { result })
            }),
        })
    }

    fn dummy_event_sink() -> AgentEventSink {
        Arc::new(|_event: AgentEvent| Box::pin(async {}))
    }

    fn decl_tool(name: &str) -> crate::pi_ai_types::Tool {
        crate::pi_ai_types::Tool {
            name: name.to_string(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            constrained_sampling: None,
        }
    }

    /// TS `declareToolChanges`: inserts a tool-delta system message before the
    /// first non-system pending message, is a no-op when the delta is empty,
    /// and declares removals.
    #[test]
    fn declare_tool_changes_inserts_and_removes() {
        let user = AgentMessage::User {
            content: vec![ContentBlock::text("hi")],
            timestamp: 0,
        };

        // Initial: [a, b] added, inserted before the user message.
        let out = declare_tool_changes(
            &[],
            &[decl_tool("a"), decl_tool("b")],
            std::slice::from_ref(&user),
        );
        assert_eq!(out.len(), 2);
        match &out[0] {
            AgentMessage::System {
                tools_added,
                tools_removed,
                ..
            } => {
                assert_eq!(tools_added.as_ref().unwrap().len(), 2);
                assert!(tools_removed.is_none());
            }
            other => panic!("expected system delta, got {other:?}"),
        }
        assert_eq!(out[1].role(), "user");

        // Already declared: no new system message.
        let context = vec![out[0].clone()];
        let out = declare_tool_changes(
            &context,
            &[decl_tool("a"), decl_tool("b")],
            std::slice::from_ref(&user),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role(), "user");

        // Removal: [a] removed.
        let out = declare_tool_changes(&context, &[decl_tool("b")], std::slice::from_ref(&user));
        assert_eq!(out.len(), 2);
        match &out[0] {
            AgentMessage::System {
                tools_removed,
                tools_added,
                ..
            } => {
                assert_eq!(tools_removed.as_ref().unwrap()[0].name, "a");
                assert!(tools_added.is_none());
            }
            other => panic!("expected removal delta, got {other:?}"),
        }
    }

    // ============================================================
    // create_error_tool_result
    // ============================================================
    #[test]
    fn test_create_error_tool_result_sync() {
        let result = create_error_tool_result("something went wrong");
        assert_eq!(result.content.len(), 1);
        match &result.content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "something went wrong"),
            _ => panic!("expected Text block"),
        }
        assert_eq!(result.details, serde_json::json!({}));
        assert!(result.terminate.is_none());
    }

    // ============================================================
    // SimpleStreamOptions passthrough to the stream function
    // ============================================================
    #[tokio::test]
    async fn test_simple_stream_options_passthrough() {
        // `AgentLoopConfig extends SimpleStreamOptions` in TS: temperature /
        // maxTokens / cacheRetention / toolChoice / serviceTier / metadata /
        // timeouts / maxRetries must reach the stream function untouched.
        use futures::stream;
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<StreamFnOptions>));
        let captured2 = captured.clone();
        let stream_fn: StreamFn = Arc::new(move |_model, _ctx, _thinking, opts| {
            *captured2.lock().unwrap() = Some(opts);
            Box::pin(async {
                let events: Box<
                    dyn futures::Stream<Item = crate::pi_ai_types::AssistantMessageEvent>
                        + Send
                        + Unpin,
                > = Box::new(stream::iter([
                    crate::pi_ai_types::AssistantMessageEvent::Done {
                        reason: crate::pi_ai_types::StopReason::Stop,
                        message: dummy_assistant_message_llm(),
                    },
                ]));
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(events)
            })
        });
        let convert_to_llm: ConvertToLlmFn = Arc::new(crate::harness::messages::convert_to_llm);
        let tool_execution = crate::pi_ai_types::ToolExecutionMode::Parallel;
        let config = AgentLoopConfig {
            model: Model {
                input_limits: None,
                prompt_cache: None,
                id: "test".into(),
                name: "test".into(),
                api: "test".into(),
                provider: "test".into(),
                base_url: "https://test.com".into(),
                reasoning: false,
                thinking_level_map: None,
                input: vec![],
                cost: crate::pi_ai_types::ModelCost {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                    tiers: vec![],
                },
                context_window: 0,
                max_tokens: 0,
                sampling_params: None,
                headers: None,
                compat: None,
            },
            reasoning: Some("high".to_string()),
            api_key: Some("test-key".into()),
            session_id: Some("sess-1".into()),
            thinking_budgets: None,
            transport: Some("auto".into()),
            max_retry_delay_ms: Some(1000),
            temperature: Some(0.7),
            max_tokens: Some(2048),
            timeout_ms: Some(30_000),
            websocket_connect_timeout_ms: Some(15_000),
            max_retries: Some(2),
            cache_retention: Some(crate::pi_ai_types::CacheRetention::Long),
            tool_choice: Some(crate::pi_ai_types::ToolChoice::Mode(
                crate::pi_ai_types::ToolChoiceMode::Auto,
            )),
            service_tier: Some("flex".into()),
            metadata: Some(serde_json::json!({ "user_id": "u1" })),
            tool_execution,
            convert_to_llm,
            transform_context: None,
            get_api_key: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            finish_turn: None,
            prepare_request: None,
            prepare_next_turn: None,
            before_tool_call: None,
            after_tool_call: None,
            on_payload: None,
            on_headers: None,
            on_provider_response: None,
        };

        run_agent_loop(
            vec![],
            (*dummy_context(vec![])).clone(),
            &config,
            &dummy_event_sink(),
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        let opts = captured.lock().unwrap().clone().expect("stream fn called");
        assert_eq!(opts.temperature, Some(0.7));
        assert_eq!(opts.max_tokens, Some(2048));
        assert_eq!(opts.timeout_ms, Some(30_000));
        assert_eq!(opts.websocket_connect_timeout_ms, Some(15_000));
        assert_eq!(opts.max_retries, Some(2));
        assert_eq!(
            opts.cache_retention,
            Some(crate::pi_ai_types::CacheRetention::Long)
        );
        assert!(matches!(
            opts.tool_choice,
            Some(crate::pi_ai_types::ToolChoice::Mode(
                crate::pi_ai_types::ToolChoiceMode::Auto
            ))
        ));
        assert_eq!(opts.service_tier.as_deref(), Some("flex"));
        assert_eq!(
            opts.metadata.as_ref().and_then(|m| m.get("user_id")),
            Some(&serde_json::json!("u1"))
        );
    }

    // ============================================================
    // should_terminate_tool_batch
    // ============================================================
    #[test]
    fn test_should_terminate_empty() {
        assert!(!should_terminate_tool_batch(&[]));
    }

    #[test]
    fn test_should_terminate_all_true() {
        let calls = vec![
            FinalizedToolCallOutcome {
                tool_call: dummy_tool_call("1", "t1", serde_json::json!({})),
                result: AgentToolResult {
                    content: vec![],
                    details: serde_json::json!({}),
                    usage: None,
                    terminate: Some(true),
                    structured_content: None,
                },
                is_error: false,
            },
            FinalizedToolCallOutcome {
                tool_call: dummy_tool_call("2", "t2", serde_json::json!({})),
                result: AgentToolResult {
                    content: vec![],
                    details: serde_json::json!({}),
                    usage: None,
                    terminate: Some(true),
                    structured_content: None,
                },
                is_error: false,
            },
        ];
        assert!(should_terminate_tool_batch(&calls));
    }

    #[test]
    fn test_should_terminate_partial() {
        let calls = vec![
            FinalizedToolCallOutcome {
                tool_call: dummy_tool_call("1", "t1", serde_json::json!({})),
                result: AgentToolResult {
                    content: vec![],
                    details: serde_json::json!({}),
                    usage: None,
                    terminate: Some(true),
                    structured_content: None,
                },
                is_error: false,
            },
            FinalizedToolCallOutcome {
                tool_call: dummy_tool_call("2", "t2", serde_json::json!({})),
                result: AgentToolResult {
                    content: vec![],
                    details: serde_json::json!({}),
                    usage: None,
                    terminate: None,
                    structured_content: None,
                },
                is_error: false,
            },
        ];
        assert!(!should_terminate_tool_batch(&calls));
    }

    // ============================================================
    // validate_tool_arguments
    // ============================================================
    #[test]
    fn test_validate_null_schema() {
        let args = serde_json::json!({"key": "value", "extra": 42});
        assert_eq!(
            validate_tool_arguments(&serde_json::Value::Null, &args).unwrap(),
            args
        );
    }

    #[test]
    fn test_validate_filters_extra_keys() {
        let schema = serde_json::json!({
            "properties": {
                "name": {"type": "string"}
            }
        });
        let args = serde_json::json!({"name": "foo", "extra": "bar"});
        let filtered = validate_tool_arguments(&schema, &args).unwrap();
        assert_eq!(filtered, serde_json::json!({"name": "foo"}));
        assert!(filtered.get("extra").is_none());
    }

    #[test]
    fn test_validate_preserves_valid_keys() {
        let schema = serde_json::json!({
            "properties": {
                "a": {},
                "b": {}
            }
        });
        let args = serde_json::json!({"a": 1, "b": 2});
        assert_eq!(
            validate_tool_arguments(&schema, &args).unwrap(),
            serde_json::json!({"a": 1, "b": 2})
        );
    }

    #[test]
    fn test_validate_non_object_args() {
        let schema = serde_json::json!({"properties": {"x": {}}});
        let args = serde_json::json!("string_arg");
        // v0.87.1 rejects non-object arguments for an object schema instead
        // of silently turning them into `{}`.
        let error = validate_tool_arguments(&schema, &args).unwrap_err();
        assert!(error.contains("expected object"), "{error}");
    }

    #[test]
    fn test_validate_schema_no_properties() {
        let schema = serde_json::json!({"type": "object"});
        let args = serde_json::json!({"keep": "me"});
        assert_eq!(validate_tool_arguments(&schema, &args).unwrap(), args);
    }

    // ============================================================
    // prepare_tool_call_arguments
    // ============================================================
    #[test]
    fn test_prepare_arguments_no_prepare_fn() {
        let tool = dummy_agent_tool(
            "test",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let call = dummy_tool_call("1", "test", serde_json::json!({"a": 1}));
        let result = prepare_tool_call_arguments(&tool, &call);
        assert_eq!(result.arguments, serde_json::json!({"a": 1}));
    }

    #[test]
    fn test_prepare_arguments_with_transform() {
        let prepare: Arc<dyn Fn(&serde_json::Value) -> serde_json::Value + Send + Sync> =
            Arc::new(|args| {
                let mut map = serde_json::Map::new();
                map.insert("transformed".to_string(), args["input"].clone());
                serde_json::Value::Object(map)
            });
        let tool = dummy_agent_tool(
            "test",
            serde_json::json!({}),
            Some(prepare),
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let call = dummy_tool_call("1", "test", serde_json::json!({"input": "hello"}));
        let result = prepare_tool_call_arguments(&tool, &call);
        assert_eq!(
            result.arguments,
            serde_json::json!({"transformed": "hello"})
        );
    }

    // ============================================================
    // extract_tool_calls
    // ============================================================
    #[test]
    fn test_extract_tool_calls_from_assistant() {
        let msg = AgentMessage::Assistant {
            content: vec![
                ContentBlock::Text {
                    text: "thinking...".to_string(),
                    text_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "tc-1".to_string(),
                    name: "read_file".to_string(),
                    arguments: serde_json::json!({"path": "foo.txt"}),
                    thought_signature: None,
                    namespace: None,
                },
                ContentBlock::ToolCall {
                    id: "tc-2".to_string(),
                    name: "write_file".to_string(),
                    arguments: serde_json::json!({"path": "bar.txt", "content": "hello"}),
                    thought_signature: None,
                    namespace: None,
                },
            ],
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test".to_string(),
            usage: Usage::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 1000,
        };
        let calls = extract_tool_calls(&msg);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "tc-1");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[1].id, "tc-2");
        assert_eq!(calls[1].name, "write_file");
    }

    #[test]
    fn test_extract_tool_calls_no_calls() {
        let msg = AgentMessage::Assistant {
            content: vec![ContentBlock::Text {
                text: "just text".to_string(),
                text_signature: None,
            }],
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test".to_string(),
            usage: Usage::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 1000,
        };
        assert!(extract_tool_calls(&msg).is_empty());
    }

    #[test]
    fn test_extract_tool_calls_non_assistant() {
        let msg = AgentMessage::User {
            content: vec![],
            timestamp: 1000,
        };
        assert!(extract_tool_calls(&msg).is_empty());
    }

    // ============================================================
    // create_tool_result_message
    // ============================================================
    #[test]
    fn test_create_tool_result_message_content() {
        let finalized = FinalizedToolCallOutcome {
            tool_call: dummy_tool_call("call-1", "my_tool", serde_json::json!({"x": 1})),
            result: AgentToolResult {
                content: vec![ContentBlock::Text {
                    text: "done".to_string(),
                    text_signature: None,
                }],
                details: serde_json::json!({"ok": true}),
                usage: None,
                terminate: None,
                structured_content: None,
            },
            is_error: false,
        };
        let msg = create_tool_result_message(&finalized);
        match msg {
            AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                details,
                is_error,
                ..
            } => {
                assert_eq!(tool_call_id, "call-1");
                assert_eq!(tool_name, "my_tool");
                assert!(!is_error);
                assert_eq!(details, serde_json::json!({"ok": true}));
                assert_eq!(content.len(), 1);
            }
            _ => panic!("expected ToolResult"),
        }
    }

    #[test]
    fn test_create_tool_result_message_error() {
        let finalized = FinalizedToolCallOutcome {
            tool_call: dummy_tool_call("call-2", "err_tool", serde_json::json!({})),
            result: AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            },
            is_error: true,
        };
        let msg = create_tool_result_message(&finalized);
        match msg {
            AgentMessage::ToolResult { is_error, .. } => assert!(is_error),
            _ => panic!("expected ToolResult"),
        }
    }

    #[test]
    fn test_create_tool_result_message_passes_usage() {
        // TS #6671: tool result usage is passed through to the ToolResultMessage
        let usage = crate::pi_ai_types::Usage {
            input: 10,
            output: 5,
            cache_read: 0,
            cache_write: 0,
            reasoning: None,
            cache_write_1h: None,
            total_tokens: 15,
            cost: crate::pi_ai_types::UsageCost::default(),
        };
        let finalized = FinalizedToolCallOutcome {
            tool_call: dummy_tool_call("call-3", "usage_tool", serde_json::json!({})),
            result: AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: Some(usage.clone()),
                terminate: None,
                structured_content: None,
            },
            is_error: false,
        };
        let msg = create_tool_result_message(&finalized);
        match msg {
            AgentMessage::ToolResult {
                usage: msg_usage, ..
            } => {
                assert_eq!(msg_usage.as_ref(), Some(&usage));
            }
            _ => panic!("expected ToolResult"),
        }
    }

    // ============================================================
    // prepare_tool_call  (async)
    // ============================================================
    #[tokio::test]
    async fn test_prepare_tool_call_tool_not_found() {
        let ctx = dummy_context(vec![]);
        let call = dummy_tool_call("1", "nonexistent", serde_json::json!({}));

        let result = prepare_tool_call(&ctx, &dummy_assistant_message(), &call, &None, &None).await;

        match result {
            PreparedOrImmediate::Immediate { is_error, .. } => assert!(is_error),
            _ => panic!("expected Immediate for missing tool"),
        }
    }

    #[tokio::test]
    async fn test_prepare_tool_call_before_hook_blocks() {
        let tool = dummy_agent_tool(
            "my_tool",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);

        let before_fn: BeforeToolCallFn = Arc::new(|_ctx, _signal| {
            Box::pin(async {
                Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("not allowed".to_string()),
                    modified_args: None,
                    terminate: None,
                })
            })
        });

        let call = dummy_tool_call("1", "my_tool", serde_json::json!({}));
        let result = prepare_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &Some(before_fn),
            &None,
        )
        .await;

        match result {
            PreparedOrImmediate::Immediate { is_error, .. } => {
                assert!(is_error);
            }
            _ => panic!("expected Immediate when blocked"),
        }
    }

    /// TS 0.84.1 (#7715): a blocked `beforeToolCall` result with
    /// `terminate: true` propagates the hint so the batch can skip the
    /// follow-up model call.
    #[tokio::test]
    async fn test_blocked_tool_call_terminate_propagates() {
        let ctx = dummy_context(vec![dummy_agent_tool(
            "my_tool",
            serde_json::json!({"properties": {}}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::Value::Null,
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        )]);
        let before_fn: BeforeToolCallFn = Arc::new(|_ctx, _signal| {
            Box::pin(async {
                Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("policy".to_string()),
                    modified_args: None,
                    terminate: Some(true),
                })
            })
        });
        let call = dummy_tool_call("1", "my_tool", serde_json::json!({}));
        let result = prepare_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &Some(before_fn),
            &None,
        )
        .await;
        match result {
            PreparedOrImmediate::Immediate { result, is_error } => {
                assert!(is_error);
                assert_eq!(
                    result.terminate,
                    Some(true),
                    "blocked result must carry terminate for batch early termination"
                );
            }
            _ => panic!("expected Immediate when blocked"),
        }
    }

    /// v0.87.1 checks the abort signal immediately after `beforeToolCall`:
    /// a signal flipped inside the hook must prevent tool execution.
    #[tokio::test]
    async fn test_prepare_tool_call_abort_inside_before_hook() {
        let tool = dummy_agent_tool(
            "my_tool",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let before_fn: BeforeToolCallFn = Arc::new(move |_ctx, _signal| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send(true);
                None
            })
        });

        let call = dummy_tool_call("1", "my_tool", serde_json::json!({}));
        let result = prepare_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &Some(before_fn),
            &Some(rx),
        )
        .await;

        match result {
            PreparedOrImmediate::Immediate { result, is_error } => {
                assert!(is_error);
                assert!(matches!(
                    &result.content[0],
                    ContentBlock::Text { text, .. } if text == "Operation aborted"
                ));
            }
            _ => panic!("expected Immediate after abort inside beforeToolCall"),
        }
    }

    /// The second v0.87.1 check also covers a signal that was already aborted
    /// before argument preparation.
    #[tokio::test]
    async fn test_prepare_tool_call_pre_aborted_signal() {
        let tool = dummy_agent_tool(
            "my_tool",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let (_tx, rx) = tokio::sync::watch::channel(true);

        let call = dummy_tool_call("1", "my_tool", serde_json::json!({}));
        let result =
            prepare_tool_call(&ctx, &dummy_assistant_message(), &call, &None, &Some(rx)).await;

        match result {
            PreparedOrImmediate::Immediate { is_error, .. } => assert!(is_error),
            _ => panic!("expected Immediate for an already-aborted signal"),
        }
    }

    #[tokio::test]
    async fn test_prepare_tool_call_before_hook_allows() {
        let schema = serde_json::json!({"properties": {"x": {}}});
        let tool = dummy_agent_tool(
            "my_tool",
            schema,
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);

        let before_fn: BeforeToolCallFn = Arc::new(|_ctx, _signal| Box::pin(async { None }));

        let call = dummy_tool_call("1", "my_tool", serde_json::json!({"x": 1}));
        let result = prepare_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &Some(before_fn),
            &None,
        )
        .await;

        match result {
            PreparedOrImmediate::Prepared { args, .. } => {
                assert_eq!(args, serde_json::json!({"x": 1}));
            }
            _ => panic!("expected Prepared"),
        }
    }

    // ============================================================
    // execute_prepared_tool_call
    // ============================================================
    #[tokio::test]
    async fn test_execute_prepared_success() {
        let execute_result = Ok(AgentToolResult {
            content: vec![ContentBlock::Text {
                text: "output".to_string(),
                text_signature: None,
            }],
            details: serde_json::json!({"status": "ok"}),
            usage: None,
            terminate: Some(false),
            structured_content: None,
        });
        let tool = dummy_agent_tool("t1", serde_json::json!({}), None, execute_result);
        let call = dummy_tool_call("1", "t1", serde_json::json!({}));

        let outcome = execute_prepared_tool_call(
            &tool,
            &call,
            &serde_json::json!({}),
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert!(!outcome.is_error);
        assert_eq!(outcome.result.content.len(), 1);
        assert_eq!(outcome.result.terminate, Some(false));
    }

    #[tokio::test]
    async fn test_execute_prepared_error() {
        let execute_result: Result<
            AgentToolResult<serde_json::Value>,
            Box<dyn std::error::Error + Send + Sync>,
        > = Err("execution failed".into());
        let tool = dummy_agent_tool("t1", serde_json::json!({}), None, execute_result);
        let call = dummy_tool_call("1", "t1", serde_json::json!({}));

        let outcome = execute_prepared_tool_call(
            &tool,
            &call,
            &serde_json::json!({}),
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert!(outcome.is_error);
        assert_eq!(outcome.result.content.len(), 1);
        match &outcome.result.content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "execution failed"),
            _ => panic!("expected error text"),
        }
    }

    #[tokio::test]
    async fn test_execute_prepared_preserves_structured_error_result() {
        let structured = AgentToolResult {
            content: vec![ContentBlock::Text {
                text: "subagent failed with details".to_string(),
                text_signature: None,
            }],
            details: serde_json::json!({"mode": "single", "exitCode": 1}),
            usage: None,
            terminate: Some(true),
            structured_content: None,
        };
        let execute_result: Result<
            AgentToolResult<serde_json::Value>,
            Box<dyn std::error::Error + Send + Sync>,
        > = Err(Box::new(ToolExecutionError::new(
            structured,
            "subagent failed",
        )));
        let tool = dummy_agent_tool("t1", serde_json::json!({}), None, execute_result);
        let call = dummy_tool_call("1", "t1", serde_json::json!({}));

        let outcome = execute_prepared_tool_call(
            &tool,
            &call,
            &serde_json::json!({}),
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert!(outcome.is_error);
        assert_eq!(
            outcome.result.details,
            serde_json::json!({"mode": "single", "exitCode": 1})
        );
        assert_eq!(outcome.result.terminate, Some(true));
        match &outcome.result.content[0] {
            ContentBlock::Text { text, .. } => {
                assert_eq!(text, "subagent failed with details");
            }
            _ => panic!("expected structured error text"),
        }
    }

    // ============================================================
    // finalize_executed_tool_call
    // ============================================================
    #[tokio::test]
    async fn test_finalize_no_hook() {
        let executed = ExecutedToolCallOutcome {
            result: AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            },
            is_error: false,
        };
        let ctx = dummy_context(vec![]);
        let call = dummy_tool_call("1", "t1", serde_json::json!({}));

        let finalized = finalize_executed_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &serde_json::json!({}),
            executed,
            &None,
            &None,
        )
        .await;

        assert!(!finalized.is_error);
        assert!(finalized.result.terminate.is_none());
    }

    #[tokio::test]
    async fn test_finalize_after_hook_modifies_result() {
        let executed = ExecutedToolCallOutcome {
            result: AgentToolResult {
                content: vec![],
                details: serde_json::json!({"original": true}),
                usage: None,
                terminate: None,
                structured_content: None,
            },
            is_error: false,
        };

        let after_fn: AfterToolCallFn = Arc::new(|_ctx, _signal| {
            Box::pin(async {
                Some(AfterToolCallResult {
                    content: Some(vec![ContentBlock::Text {
                        text: "modified".to_string(),
                        text_signature: None,
                    }]),
                    details: Some(serde_json::json!({"modified": true})),
                    is_error: Some(true),
                    terminate: Some(true),
                    usage: None,
                    structured_content: None,
                })
            })
        });

        let ctx = dummy_context(vec![]);
        let call = dummy_tool_call("1", "t1", serde_json::json!({}));

        let finalized = finalize_executed_tool_call(
            &ctx,
            &dummy_assistant_message(),
            &call,
            &serde_json::json!({}),
            executed,
            &Some(after_fn),
            &None,
        )
        .await;

        assert!(finalized.is_error);
        assert_eq!(finalized.result.terminate, Some(true));
        assert_eq!(
            finalized.result.details,
            serde_json::json!({"modified": true})
        );
        match &finalized.result.content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "modified"),
            _ => panic!("expected modified text"),
        }
    }

    // ============================================================
    // execute_tool_calls_sequential
    // ============================================================
    #[tokio::test]
    async fn test_sequential_basic() {
        let tool = dummy_agent_tool(
            "adder",
            serde_json::json!({"properties": {"x": {}, "y": {}}}),
            None,
            Ok(AgentToolResult {
                content: vec![ContentBlock::Text {
                    text: "3".to_string(),
                    text_signature: None,
                }],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let calls = vec![dummy_tool_call(
            "1",
            "adder",
            serde_json::json!({"x": 1, "y": 2}),
        )];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls_sequential(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 1);
        assert!(!batch.terminate);
        match &batch.messages[0] {
            AgentMessage::ToolResult {
                tool_name,
                is_error,
                ..
            } => {
                assert_eq!(tool_name, "adder");
                assert!(!is_error);
            }
            _ => panic!("expected ToolResult"),
        }
    }

    #[tokio::test]
    async fn test_sequential_terminate_all() {
        let tool = dummy_agent_tool(
            "exit",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: Some(true),
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let calls = vec![dummy_tool_call("1", "exit", serde_json::json!({}))];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls_sequential(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert!(batch.terminate);
    }

    #[tokio::test]
    async fn test_sequential_error_continues() {
        let err_result: Result<
            AgentToolResult<serde_json::Value>,
            Box<dyn std::error::Error + Send + Sync>,
        > = Err("fail".into());
        let ok_result = Ok(AgentToolResult {
            content: vec![ContentBlock::Text {
                text: "ok".to_string(),
                text_signature: None,
            }],
            details: serde_json::json!({}),
            usage: None,
            terminate: None,
            structured_content: None,
        });

        let err_tool = dummy_agent_tool("err", serde_json::json!({}), None, err_result);
        let ok_tool = dummy_agent_tool("ok", serde_json::json!({}), None, ok_result);
        let ctx = dummy_context(vec![err_tool, ok_tool]);
        let calls = vec![
            dummy_tool_call("1", "err", serde_json::json!({})),
            dummy_tool_call("2", "ok", serde_json::json!({})),
        ];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls_sequential(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 2);
        match &batch.messages[0] {
            AgentMessage::ToolResult { is_error, .. } => assert!(is_error),
            _ => panic!("expected ToolResult"),
        }
        match &batch.messages[1] {
            AgentMessage::ToolResult { is_error, .. } => assert!(!is_error),
            _ => panic!("expected ToolResult"),
        }
    }

    // ============================================================
    // execute_tool_calls_parallel
    // ============================================================
    #[tokio::test]
    async fn test_parallel_basic() {
        let tool_a = dummy_agent_tool(
            "greet_a",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![ContentBlock::Text {
                    text: "hi".to_string(),
                    text_signature: None,
                }],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let tool_b = dummy_agent_tool(
            "greet_b",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![ContentBlock::Text {
                    text: "hi".to_string(),
                    text_signature: None,
                }],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool_a, tool_b]);
        let calls = vec![
            dummy_tool_call("1", "greet_a", serde_json::json!({})),
            dummy_tool_call("2", "greet_b", serde_json::json!({})),
        ];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls_parallel(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 2);
        assert!(!batch.terminate);
    }

    #[tokio::test]
    async fn test_parallel_mixed_immediate_and_lazy() {
        // First call: tool not found -> Immediate error
        // Second call: valid tool -> Lazy execution
        let found_tool = dummy_agent_tool(
            "found",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![ContentBlock::Text {
                    text: "found".to_string(),
                    text_signature: None,
                }],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![found_tool]);
        let calls = vec![
            dummy_tool_call("1", "missing", serde_json::json!({})),
            dummy_tool_call("2", "found", serde_json::json!({})),
        ];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls_parallel(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 2);
        match &batch.messages[0] {
            AgentMessage::ToolResult {
                tool_name,
                is_error,
                ..
            } => {
                assert_eq!(tool_name, "missing");
                assert!(is_error);
            }
            _ => panic!("expected ToolResult"),
        }
        match &batch.messages[1] {
            AgentMessage::ToolResult {
                tool_name,
                is_error,
                ..
            } => {
                assert_eq!(tool_name, "found");
                assert!(!is_error);
            }
            _ => panic!("expected ToolResult"),
        }
    }

    /// Prepared calls must run **concurrently** (TS
    /// `Promise.all(finalizedCalls.map((entry) => entry()))`): two 120ms tools
    /// finish in roughly one tool's time, and both start before either ends.
    #[tokio::test]
    async fn test_parallel_executes_concurrently() {
        let started = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
        let make_tool = |name: &'static str| -> Arc<DynTool> {
            let started = started.clone();
            Arc::new(AgentTool {
                constrained_sampling: None,
                name: name.to_string(),
                description: String::new(),
                label: name.to_string(),
                prompt_snippet: None,
                prompt_guidelines: None,
                parameters_schema: serde_json::json!({}),
                execution_mode: None,
                prepare_arguments: None,
                execute: Arc::new(move |_id, _args, _signal, _on_update| {
                    let started = started.clone();
                    Box::pin(async move {
                        started
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(std::time::Instant::now());
                        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                        Ok(AgentToolResult {
                            content: vec![],
                            details: serde_json::json!({}),
                            usage: None,
                            terminate: None,
                            structured_content: None,
                        })
                    })
                }),
            })
        };
        let ctx = dummy_context(vec![make_tool("slow_a"), make_tool("slow_b")]);
        let calls = vec![
            dummy_tool_call("1", "slow_a", serde_json::json!({})),
            dummy_tool_call("2", "slow_b", serde_json::json!({})),
        ];
        let msg = dummy_assistant_message();

        let t0 = std::time::Instant::now();
        let batch = execute_tool_calls_parallel(
            &ctx,
            &msg,
            &calls,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;
        let elapsed = t0.elapsed();

        assert_eq!(batch.messages.len(), 2);
        assert!(
            elapsed < std::time::Duration::from_millis(230),
            "two 120ms tools must overlap, took {elapsed:?}"
        );
        let starts = started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(starts.len(), 2, "both tools ran");
        let gap = starts[1].duration_since(starts[0]);
        assert!(
            gap < std::time::Duration::from_millis(60),
            "second tool must start while the first is still running (gap {gap:?})"
        );
    }

    /// A call prepared before the abort must not start afterwards: it
    /// finalizes as an "Operation aborted" error (TS `executeToolCallsParallel`).
    #[tokio::test]
    async fn test_parallel_preflight_abort_skips_prepared_execution() {
        let executed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool: Arc<DynTool> = {
            let executed = executed.clone();
            Arc::new(AgentTool {
                constrained_sampling: None,
                name: "t1".to_string(),
                description: String::new(),
                label: "t1".to_string(),
                prompt_snippet: None,
                prompt_guidelines: None,
                parameters_schema: serde_json::json!({}),
                execution_mode: None,
                prepare_arguments: None,
                execute: Arc::new(move |_id, _args, _signal, _on_update| {
                    let executed = executed.clone();
                    Box::pin(async move {
                        executed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(AgentToolResult {
                            content: vec![],
                            details: serde_json::json!({}),
                            usage: None,
                            terminate: None,
                            structured_content: None,
                        })
                    })
                }),
            })
        };
        let ctx = dummy_context(vec![tool]);
        let calls = vec![dummy_tool_call("1", "t1", serde_json::json!({}))];
        let msg = dummy_assistant_message();

        // The preflight hook aborts the run without blocking the call.
        let (tx, rx) = tokio::sync::watch::channel(false);
        let before: BeforeToolCallFn = Arc::new(move |_ctx, _signal| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send(true);
                None
            })
        });

        let batch = execute_tool_calls_parallel(
            &ctx,
            &msg,
            &calls,
            &Some(before),
            &None,
            &Some(rx),
            &dummy_event_sink(),
        )
        .await;

        assert!(
            !executed.load(std::sync::atomic::Ordering::SeqCst),
            "a call prepared before the abort must not execute"
        );
        assert_eq!(batch.messages.len(), 1);
        match &batch.messages[0] {
            AgentMessage::ToolResult {
                content, is_error, ..
            } => {
                assert!(is_error, "aborted call is an error result");
                assert!(
                    matches!(
                        content.first(),
                        Some(ContentBlock::Text { text, .. }) if text == "Operation aborted"
                    ),
                    "unexpected content: {content:?}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // ============================================================
    // execute_tool_calls  (dispatcher)
    // ============================================================
    #[tokio::test]
    async fn test_dispatcher_parallel_by_default() {
        let tool = dummy_agent_tool(
            "t1",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let calls = vec![dummy_tool_call("1", "t1", serde_json::json!({}))];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls(
            &ctx,
            &msg,
            &calls,
            ToolExecutionMode::Parallel,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 1);
    }

    #[tokio::test]
    async fn test_dispatcher_sequential_mode() {
        let tool = dummy_agent_tool(
            "t1",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        );
        let ctx = dummy_context(vec![tool]);
        let calls = vec![dummy_tool_call("1", "t1", serde_json::json!({}))];
        let msg = dummy_assistant_message();

        let batch = execute_tool_calls(
            &ctx,
            &msg,
            &calls,
            ToolExecutionMode::Sequential,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 1);
    }

    #[tokio::test]
    async fn test_dispatcher_tool_level_sequential_forces_sequential() {
        // Tool with execution_mode = Sequential should force sequential even if mode is Parallel
        let seq_tool = Arc::new(AgentTool {
            constrained_sampling: None,
            name: "seq".to_string(),
            description: String::new(),
            label: "seq".to_string(),
            prompt_snippet: None,
            prompt_guidelines: None,
            parameters_schema: serde_json::json!({}),
            execution_mode: Some(ToolExecutionMode::Sequential),
            prepare_arguments: None,
            execute: Arc::new(|_id, _args, _signal, _on_update| {
                Box::pin(async {
                    Ok(AgentToolResult {
                        content: vec![],
                        details: serde_json::json!({}),
                        usage: None,
                        terminate: None,
                        structured_content: None,
                    })
                })
            }),
        });
        let ctx = dummy_context(vec![seq_tool]);
        let calls = vec![dummy_tool_call("1", "seq", serde_json::json!({}))];
        let msg = dummy_assistant_message();

        // Even with parallel mode, the tool's own execution mode should force sequential
        let batch = execute_tool_calls(
            &ctx,
            &msg,
            &calls,
            ToolExecutionMode::Parallel,
            &None,
            &None,
            &None,
            &dummy_event_sink(),
        )
        .await;

        assert_eq!(batch.messages.len(), 1);
    }

    // ============================================================
    // agent_loop / agent_loop_continue wrapper tests
    // ============================================================

    /// Create a StreamFn that returns immediately with an empty assistant message (no tool calls).
    fn empty_stream_fn() -> StreamFn {
        Arc::new(|_model, _context, _thinking, _opts| {
            let stream: crate::pi_ai_types::StreamResponse = Box::new(futures::stream::empty());
            Box::pin(async move { Ok(stream) })
        })
    }

    fn minimal_loop_config() -> AgentLoopConfig {
        AgentLoopConfig {
            model: Model {
                input_limits: None,
                prompt_cache: None,
                id: "test".into(),
                name: "test".into(),
                api: "test".into(),
                provider: "test".into(),
                base_url: "https://test.com".into(),
                reasoning: false,
                thinking_level_map: None,
                input: vec![],
                cost: crate::pi_ai_types::ModelCost {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                    tiers: vec![],
                },
                context_window: 100_000,
                max_tokens: 4096,
                sampling_params: None,
                headers: None,
                compat: None,
            },
            reasoning: None,
            api_key: None,
            session_id: None,
            thinking_budgets: None,
            transport: None,
            max_retry_delay_ms: None,
            temperature: None,
            max_tokens: None,
            timeout_ms: None,
            websocket_connect_timeout_ms: None,
            max_retries: None,
            cache_retention: None,
            tool_choice: None,
            service_tier: None,
            metadata: None,
            tool_execution: ToolExecutionMode::Parallel,
            convert_to_llm: Arc::new(|_msgs| vec![]),
            transform_context: None,
            get_api_key: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            finish_turn: None,
            prepare_request: None,
            prepare_next_turn: None,
            before_tool_call: None,
            after_tool_call: None,
            on_payload: None,
            on_headers: None,
            on_provider_response: None,
        }
    }

    #[tokio::test]
    async fn test_agent_loop_wrapper_emits_events() {
        use futures::StreamExt;

        let context = AgentContext {
            system_prompt: "test".into(),
            messages: vec![],
            tools: vec![].into(),
        };

        let prompt = AgentMessage::User {
            content: vec![],
            timestamp: 1000,
        };

        let stream = agent_loop(
            vec![prompt],
            context,
            minimal_loop_config(),
            None,
            empty_stream_fn(),
        );

        let events: Vec<AgentEvent> = stream.collect().await;

        // Should at minimum contain AgentStart and AgentEnd
        assert!(events.iter().any(|e| matches!(e, AgentEvent::AgentStart)));
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::AgentEnd { .. })));
    }

    #[test]
    #[should_panic(expected = "Cannot continue: no messages in context")]
    fn test_agent_loop_continue_empty_context() {
        let context = AgentContext {
            system_prompt: "".into(),
            messages: vec![],
            tools: vec![].into(),
        };
        let _stream = agent_loop_continue(context, minimal_loop_config(), None, empty_stream_fn());
    }

    #[test]
    #[should_panic(expected = "Cannot continue from message role: assistant")]
    fn test_agent_loop_continue_assistant_context() {
        let context = AgentContext {
            system_prompt: "".into(),
            messages: vec![AgentMessage::Assistant {
                content: vec![],
                api: "t".into(),
                provider: "t".into(),
                model: "t".into(),
                usage: Usage::default(),
                stop_reason: Some(StopReason::Stop),
                error_message: None,
                timestamp: 0,
            }],
            tools: vec![].into(),
        };
        let _stream = agent_loop_continue(context, minimal_loop_config(), None, empty_stream_fn());
    }

    // ============================================================
    // finishTurn / prepareRequest (TS 0.87 boundaries)
    // ============================================================

    /// Stream fn that returns a single completed assistant message (no tools).
    fn done_stream_fn() -> StreamFn {
        Arc::new(|_model, _ctx, _thinking, _opts| done_stream_fn_inner())
    }

    /// Stream fn that answers with one tool call, so the loop runs another turn.
    fn tool_call_stream_fn(id: &'static str, name: &'static str) -> StreamFn {
        Arc::new(move |_model, _ctx, _thinking, _opts| {
            Box::pin(async move {
                let mut message = dummy_assistant_message_llm();
                message.content = vec![ContentBlock::ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: serde_json::json!({}),
                    namespace: None,
                    thought_signature: None,
                }];
                message.stop_reason = StopReason::ToolUse;
                let events: Box<
                    dyn futures::Stream<Item = crate::pi_ai_types::AssistantMessageEvent>
                        + Send
                        + Unpin,
                > = Box::new(futures::stream::iter([
                    crate::pi_ai_types::AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message,
                    },
                ]));
                Ok(events)
            })
        })
    }

    fn user_prompt() -> AgentMessage {
        AgentMessage::User {
            content: vec![ContentBlock::text("hi")],
            timestamp: 1000,
        }
    }

    fn test_context() -> AgentContext {
        AgentContext {
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![].into(),
        }
    }

    #[tokio::test]
    async fn test_finish_turn_runs_before_turn_end_and_can_end_run() {
        let order: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

        let finish_turn: FinishTurnFn = {
            let order = order.clone();
            Arc::new(move |_ctx: AgentTurnContext, _sig| {
                let order = order.clone();
                Box::pin(async move {
                    order.lock().unwrap().push("finish".into());
                    Some(AgentTurnDecision::End)
                })
            })
        };

        let emit: AgentEventSink = {
            let order = order.clone();
            Arc::new(move |event| {
                let name = match event {
                    AgentEvent::TurnEnd { .. } => "turn_end",
                    AgentEvent::AgentEnd { .. } => "agent_end",
                    _ => "other",
                };
                order.lock().unwrap().push(name.into());
                Box::pin(async {})
            })
        };

        let mut config = minimal_loop_config();
        config.finish_turn = Some(finish_turn);

        run_agent_loop(
            vec![user_prompt()],
            test_context(),
            &config,
            &emit,
            &None,
            &done_stream_fn(),
        )
        .await
        .unwrap();

        let log = order.lock().unwrap().clone();
        let finish = log
            .iter()
            .position(|s| s == "finish")
            .expect("finishTurn ran");
        let turn_end = log.iter().position(|s| s == "turn_end").expect("turn_end");
        let agent_end = log
            .iter()
            .position(|s| s == "agent_end")
            .expect("agent_end");
        assert!(
            finish < turn_end,
            "finishTurn runs before turn_end: {log:?}"
        );
        assert!(turn_end < agent_end, "turn_end before agent_end: {log:?}");
    }

    /// `prepareNextTurn` only runs when another turn actually starts, and the
    /// messages it returns are appended (with lifecycle events) before the next
    /// request (TS #6879 / `AgentLoopTurnUpdate.messages`).
    #[tokio::test]
    async fn test_prepare_next_turn_runs_once_per_following_turn() {
        // First request answers with a tool call so a second turn starts; the
        // second answers finally.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stream_fn: StreamFn = {
            let calls = calls.clone();
            Arc::new(move |_model, _ctx, _thinking, _opts| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    tool_call_stream_fn("1", "read")(_model, _ctx, _thinking, _opts)
                } else {
                    done_stream_fn_inner()
                }
            })
        };

        let prepared_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prepare: PrepareNextTurnFn = {
            let prepared_calls = prepared_calls.clone();
            Arc::new(move |_turn: AgentTurnContext, _sig| {
                let prepared_calls = prepared_calls.clone();
                Box::pin(async move {
                    prepared_calls.fetch_add(1, Ordering::SeqCst);
                    Some(crate::types::AgentLoopTurnUpdate {
                        messages: Some(vec![AgentMessage::Custom {
                            custom_type: "steer".to_string(),
                            content: crate::types::CustomContent::Text("context note".to_string()),
                            display: false,
                            details: None,
                            timestamp: 0,
                        }]),
                        ..Default::default()
                    })
                })
            })
        };

        let mut config = minimal_loop_config();
        config.prepare_next_turn = Some(prepare);
        // The tool call must execute so the loop continues.
        let mut context = test_context();
        context.tools = Some(vec![dummy_agent_tool(
            "read",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        )]);

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: AgentEventSink = {
            let events = events.clone();
            Arc::new(move |event: AgentEvent| {
                let events = events.clone();
                Box::pin(async move {
                    events
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                })
            })
        };

        run_agent_loop(
            vec![user_prompt()],
            context,
            &config,
            &sink,
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        assert_eq!(
            prepared_calls.load(Ordering::SeqCst),
            1,
            "preparation runs once, for the turn that follows the tool call"
        );

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_events: Vec<&AgentEvent> = events
            .iter()
            .filter(|e| match e {
                AgentEvent::MessageStart { message } => matches!(
                    message.as_ref(),
                    AgentMessage::Custom { custom_type, .. } if custom_type == "steer"
                ),
                AgentEvent::MessageEnd { message } => matches!(
                    message,
                    AgentMessage::Custom { custom_type, .. } if custom_type == "steer"
                ),
                _ => false,
            })
            .collect();
        assert_eq!(
            custom_events.len(),
            2,
            "the prepared message gets message_start and message_end: {custom_events:?}"
        );

        // It lands after `turn_start` (TS emits the boundary first) and before
        // the provider request that follows it.
        let turn_start_index = events
            .iter()
            .position(|e| matches!(e, AgentEvent::TurnStart))
            .expect("a second turn started");
        let custom_index = events
            .iter()
            .position(|e| {
                matches!(
                    e,
                    AgentEvent::MessageStart { message }
                        if matches!(message.as_ref(), AgentMessage::Custom { .. })
                )
            })
            .expect("prepared message emitted");
        let next_request_index = events
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                *i > custom_index
                    && matches!(
                        e,
                        AgentEvent::MessageStart { message }
                            if matches!(message.as_ref(), AgentMessage::Assistant { .. })
                    )
            })
            .map(|(i, _)| i)
            .next()
            .expect("the following request streams an assistant message");
        assert!(
            turn_start_index < custom_index,
            "turn_start precedes the prepared messages (TS order)"
        );
        assert!(
            custom_index < next_request_index,
            "prepared messages are appended before the following provider request"
        );
    }

    /// A changed tool loadout is announced even when there is nothing to append:
    /// the declaration call is unconditional (TS `declareToolChanges`).
    #[tokio::test]
    async fn test_tool_loadout_change_is_declared_without_pending_messages() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stream_fn: StreamFn = {
            let calls = calls.clone();
            Arc::new(move |_model, _ctx, _thinking, _opts| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    tool_call_stream_fn("1", "read")(_model, _ctx, _thinking, _opts)
                } else {
                    done_stream_fn_inner()
                }
            })
        };

        // The turn after the tool call gains a second executable tool, and adds
        // no messages of its own.
        let prepare: PrepareNextTurnFn = Arc::new(move |turn: AgentTurnContext, _sig| {
            Box::pin(async move {
                let mut context = (*turn.context).clone();
                context.tools = Some(vec![
                    dummy_agent_tool(
                        "read",
                        serde_json::json!({}),
                        None,
                        Ok(AgentToolResult {
                            content: vec![],
                            details: serde_json::json!({}),
                            usage: None,
                            terminate: None,
                            structured_content: None,
                        }),
                    ),
                    dummy_agent_tool(
                        "write",
                        serde_json::json!({}),
                        None,
                        Ok(AgentToolResult {
                            content: vec![],
                            details: serde_json::json!({}),
                            usage: None,
                            terminate: None,
                            structured_content: None,
                        }),
                    ),
                ]);
                Some(crate::types::AgentLoopTurnUpdate {
                    context: Some(context),
                    messages: None,
                    ..Default::default()
                })
            })
        });

        let mut config = minimal_loop_config();
        config.prepare_next_turn = Some(prepare);

        let mut context = test_context();
        context.tools = Some(vec![dummy_agent_tool(
            "read",
            serde_json::json!({}),
            None,
            Ok(AgentToolResult {
                content: vec![],
                details: serde_json::json!({}),
                usage: None,
                terminate: None,
                structured_content: None,
            }),
        )]);

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: AgentEventSink = {
            let events = events.clone();
            Arc::new(move |event: AgentEvent| {
                let events = events.clone();
                Box::pin(async move {
                    events
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event);
                })
            })
        };

        run_agent_loop(
            vec![user_prompt()],
            context,
            &config,
            &sink,
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let declared_write = events.iter().any(|e| match e {
            AgentEvent::MessageStart { message } => match message.as_ref() {
                AgentMessage::System { tools_added, .. } => tools_added
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|t| t.name == "write")),
                _ => false,
            },
            AgentEvent::MessageEnd { message } => match message {
                AgentMessage::System { tools_added, .. } => tools_added
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|t| t.name == "write")),
                _ => false,
            },
            _ => false,
        });
        assert!(
            declared_write,
            "the newly executable tool is declared even with no pending messages"
        );
    }

    /// A terminating turn must not run `prepareNextTurn` (nothing follows).
    #[tokio::test]
    async fn test_prepare_next_turn_skipped_on_the_final_turn() {
        let prepared_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prepare: PrepareNextTurnFn = {
            let prepared_calls = prepared_calls.clone();
            Arc::new(move |_turn, _sig| {
                let prepared_calls = prepared_calls.clone();
                Box::pin(async move {
                    prepared_calls.fetch_add(1, Ordering::SeqCst);
                    None
                })
            })
        };
        let mut config = minimal_loop_config();
        config.prepare_next_turn = Some(prepare);

        run_agent_loop(
            vec![user_prompt()],
            test_context(),
            &config,
            &dummy_event_sink(),
            &None,
            &done_stream_fn(),
        )
        .await
        .unwrap();

        assert_eq!(
            prepared_calls.load(Ordering::SeqCst),
            0,
            "a final turn does not prepare another one"
        );
    }

    #[tokio::test]
    async fn test_finish_turn_continue_triggers_one_extra_request() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stream_fn: StreamFn = {
            let calls = calls.clone();
            Arc::new(move |_model, _ctx, _thinking, _opts| {
                calls.fetch_add(1, Ordering::SeqCst);
                done_stream_fn_inner()
            })
        };

        let finishes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finish_turn: FinishTurnFn = {
            let finishes = finishes.clone();
            Arc::new(move |_ctx: AgentTurnContext, _sig| {
                let finishes = finishes.clone();
                Box::pin(async move {
                    // First turn requests a continuation, second turn ends.
                    let n = finishes.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Some(AgentTurnDecision::Continue)
                    } else {
                        Some(AgentTurnDecision::End)
                    }
                })
            })
        };

        let mut config = minimal_loop_config();
        config.finish_turn = Some(finish_turn);

        run_agent_loop(
            vec![user_prompt()],
            test_context(),
            &config,
            &dummy_event_sink(),
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "`continue` schedules exactly one extra request"
        );
    }

    #[tokio::test]
    async fn test_prepare_request_runs_before_first_request() {
        let seen_model: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let stream_fn: StreamFn = {
            let seen_model = seen_model.clone();
            Arc::new(move |model, _ctx, _thinking, _opts| {
                *seen_model.lock().unwrap() = Some(model.id.clone());
                done_stream_fn_inner()
            })
        };

        let prepare_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prepare_request: PrepareRequestFn = {
            let prepare_calls = prepare_calls.clone();
            Arc::new(move |_req: PrepareRequestContext, _sig| {
                let prepare_calls = prepare_calls.clone();
                Box::pin(async move {
                    prepare_calls.fetch_add(1, Ordering::SeqCst);
                    Some(AgentRequestUpdate {
                        model: Some(model_with_id("overridden")),
                        ..Default::default()
                    })
                })
            })
        };

        let mut config = minimal_loop_config();
        config.prepare_request = Some(prepare_request);

        run_agent_loop(
            vec![user_prompt()],
            test_context(),
            &config,
            &dummy_event_sink(),
            &None,
            &stream_fn,
        )
        .await
        .unwrap();

        assert_eq!(prepare_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen_model.lock().unwrap().as_deref(),
            Some("overridden"),
            "prepareRequest model override reaches the provider request"
        );
    }

    #[allow(clippy::type_complexity)]
    fn done_stream_fn_inner() -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        crate::pi_ai_types::StreamResponse,
                        Box<dyn std::error::Error + Send + Sync>,
                    >,
                > + Send,
        >,
    > {
        Box::pin(async {
            let events: Box<
                dyn futures::Stream<Item = crate::pi_ai_types::AssistantMessageEvent>
                    + Send
                    + Unpin,
            > = Box::new(futures::stream::iter([
                crate::pi_ai_types::AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: dummy_assistant_message_llm(),
                },
            ]));
            Ok(events)
        })
    }

    fn model_with_id(id: &str) -> Model {
        let mut model = minimal_loop_config().model;
        model.id = id.to_string();
        model
    }
}
