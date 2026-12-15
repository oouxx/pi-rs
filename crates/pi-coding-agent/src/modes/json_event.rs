//! Mirror of TS `modes/json-event.ts` — the session-event wire shape shared by
//! the JSON (`--mode json`) and RPC stdout protocols.
//!
//! Matches TS 0.84 `toJsonEvent()`: non-`message_update` events pass through
//! unchanged; `message_update` carries only the delta (`{type, usage,
//! assistantMessageEvent}`), with the cumulative `message` snapshot removed.
use serde_json::Value;

use pi_agent_core::types::AgentMessage;

use crate::core::agent_session::AgentSessionEvent;

/// Serialize an `AssistantMessageEvent` without its cumulative `partial`
/// snapshot (TS `toJsonAssistantMessageEvent`). Avoids serializing the full
/// partial message only to strip it afterwards.
fn assistant_event_without_partial(
    event: &pi_agent_core::pi_ai::types::AssistantMessageEvent,
) -> Value {
    use pi_agent_core::pi_ai::types::{AssistantMessageEvent as E, ContentBlock};
    match event {
        E::Start { .. } => serde_json::json!({ "type": "start" }),
        E::TextStart { content_index, .. } => serde_json::json!({
            "type": "text_start",
            "contentIndex": content_index,
        }),
        E::TextDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "text_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        E::TextEnd {
            content_index,
            content,
            ..
        } => serde_json::json!({
            "type": "text_end",
            "contentIndex": content_index,
            "content": content,
        }),
        E::ThinkingStart { content_index, .. } => serde_json::json!({
            "type": "thinking_start",
            "contentIndex": content_index,
        }),
        E::ThinkingDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "thinking_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        E::ThinkingEnd {
            content_index,
            content,
            ..
        } => serde_json::json!({
            "type": "thinking_end",
            "contentIndex": content_index,
            "content": content,
        }),
        E::ToolCallStart {
            content_index,
            partial,
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), Value::String("toolcall_start".into()));
            obj.insert(
                "contentIndex".into(),
                Value::Number((*content_index).into()),
            );
            if let Some(ContentBlock::ToolCall { id, name, .. }) =
                partial.content.get(*content_index)
            {
                obj.insert("id".into(), Value::String(id.clone()));
                obj.insert("toolName".into(), Value::String(name.clone()));
            }
            Value::Object(obj)
        }
        E::ToolCallDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "toolcall_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        E::ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => serde_json::json!({
            "type": "toolcall_end",
            "contentIndex": content_index,
            "toolCall": tool_call,
        }),
        E::Done { .. } | E::Error { .. } => {
            // Not emitted during message_update in practice; keep passthrough
            // which contains no `partial` to strip.
            serde_json::to_value(event).unwrap_or(Value::Null)
        }
    }
}

/// Convert a session event to its JSON wire shape (TS `toJsonEvent()`).
pub fn to_json_event(event: &AgentSessionEvent) -> Value {
    let AgentSessionEvent::MessageUpdate {
        message,
        assistant_message_event,
    } = event
    else {
        return serde_json::to_value(event).unwrap_or(Value::Null);
    };

    // TS throws "message_update message is not an assistant message" here; we
    // skip defensively so a broken producer can never crash the stream.
    let AgentMessage::Assistant { usage, .. } = message else {
        return Value::Null;
    };

    let ame = assistant_event_without_partial(assistant_message_event);
    serde_json::json!({
        "type": "message_update",
        "usage": usage,
        "assistantMessageEvent": ame,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use pi_agent_core::pi_ai::types::AssistantMessageEvent;

    use super::*;
    use crate::core::agent_session::AgentSessionEvent;

    fn sample_assistant_message() -> pi_agent_core::pi_ai::types::AssistantMessage {
        serde_json::from_value(serde_json::json!({
            "content": [],
            "api": "openai-completions",
            "provider": "openai",
            "model": "gpt-5.5",
            "usage": {"input": 10, "output": 5, "cacheRead": 2, "cacheWrite": 0,
                      "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0,
                               "cacheWrite": 0.0, "total": 0.0}},
            "stopReason": "stop",
            "timestamp": 0
        }))
        .unwrap()
    }

    fn sample_agent_message() -> pi_agent_core::types::AgentMessage {
        serde_json::from_value(serde_json::json!({
            "role": "assistant",
            "content": [],
            "api": "openai-completions",
            "provider": "openai",
            "model": "gpt-5.5",
            "usage": {"input": 10, "output": 5, "cacheRead": 2, "cacheWrite": 0,
                      "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0,
                               "cacheWrite": 0.0, "total": 0.0}},
            "stopReason": "stop",
            "timestamp": 0
        }))
        .unwrap()
    }

    #[test]
    fn non_message_update_passes_through() {
        let e = AgentSessionEvent::MessageEnd {
            message: sample_agent_message(),
        };
        let v = to_json_event(&e);
        assert_eq!(v["type"], "message_end");
        // Non-message_update events keep their full payload (matching TS
        // `toJsonEvent` passthrough).
        assert!(v.get("message").is_some(), "message_end keeps message");
    }

    /// `toolcall_start` drops `partial` but carries the tool's identity, so a
    /// consumer can label the call before arguments stream in
    /// (TS #7953 `toJsonAssistantMessageEvent`).
    #[test]
    fn toolcall_start_exposes_id_and_tool_name() {
        let mut partial = sample_assistant_message();
        partial.content = vec![pi_agent_core::pi_ai::types::ContentBlock::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            namespace: None,
            thought_signature: None,
        }];
        let e = AgentSessionEvent::MessageUpdate {
            message: sample_agent_message(),
            assistant_message_event: AssistantMessageEvent::ToolCallStart {
                content_index: 0,
                partial: std::sync::Arc::new(partial),
            },
        };
        let v = to_json_event(&e);
        let ame = &v["assistantMessageEvent"];
        assert_eq!(ame["type"], "toolcall_start");
        assert!(ame.get("partial").is_none(), "partial stays off the wire");
        assert_eq!(ame["id"], "call_1");
        assert_eq!(ame["toolName"], "read");
    }

    #[test]
    fn message_update_strips_message_and_partial_keeps_usage() {
        let e = AgentSessionEvent::MessageUpdate {
            message: sample_agent_message(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".into(),
                partial: std::sync::Arc::new(sample_assistant_message()),
            },
        };
        let v = to_json_event(&e);
        assert_eq!(v["type"], "message_update");
        // Cumulative `message` snapshot removed (TS 0.84 delta-only wire).
        assert!(
            v.get("message").is_none(),
            "cumulative message must be stripped on the wire"
        );
        // Cumulative usage preserved (constant size).
        assert_eq!(v["usage"]["input"], 10);
        assert_eq!(v["usage"]["output"], 5);
        // Delta event keeps its fields, minus the cumulative partial snapshot.
        assert_eq!(v["assistantMessageEvent"]["type"], "text_delta");
        assert_eq!(v["assistantMessageEvent"]["contentIndex"], 0);
        assert_eq!(v["assistantMessageEvent"]["delta"], "hi");
        assert!(
            v["assistantMessageEvent"].get("partial").is_none(),
            "partial must be stripped on the wire (TS toJsonEvent)"
        );
    }

    #[test]
    fn message_update_without_partial_keeps_event_unchanged() {
        // (Our Rust type always carries `partial`, so the no-partial branch is
        // unreachable; assert the wire shape is still correct.)
        let e = AgentSessionEvent::MessageUpdate {
            message: sample_agent_message(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".into(),
                partial: std::sync::Arc::new(sample_assistant_message()),
            },
        };
        let v = to_json_event(&e);
        assert_eq!(v["type"], "message_update");
        assert!(v.get("message").is_none());
        assert!(v["assistantMessageEvent"].get("partial").is_none());
        assert_eq!(v["assistantMessageEvent"]["delta"], "hi");
    }
}
