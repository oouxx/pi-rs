//! Projection of the session layer's protocol-v1 updates onto ACP **v2**
//! `session/update` notifications (preview).
//!
//! The pi session layer ([`super::super::session`]) is version-agnostic apart
//! from the ACP payloads it emits: it produces v1 [`acp::SessionUpdate`] values.
//! Serving v2 therefore reuses the whole session/registry/translation stack and
//! projects each v1 update onto its v2 equivalent here. The protocol docs
//! recommend exactly this shape ("keep two thin protocol layers behind shared
//! application logic"), while noting that a v1 projection cannot express every
//! v2 concept; the gaps are listed in `docs/ACP_V2.md`.
//!
//! Covered projections:
//!
//! | v1 update | v2 update |
//! | --- | --- |
//! | `agent_message_chunk` / `agent_thought_chunk` / `user_message_chunk` | same, with the now-required `messageId` |
//! | `tool_call` | `tool_call_update` (the first upsert creates the call) |
//! | `tool_call_update` | `tool_call_update`, patch semantics preserved |
//! | terminal `_meta` (`terminal_info` / `terminal_output` / `terminal_exit`) | `terminal_update` + base64 `terminal_output_chunk` |
//! | `plan` | `plan_update` (`type: "items"`, stable `planId`) |
//! | `available_commands_update` | same, tagged unions added |
//! | `config_option_update` | same, `configId` / `groupId` renames |
//! | `session_info_update` | same |
//! | `current_mode_update` | dropped (removed in v2; modes are config options) |

use std::collections::{HashMap, HashSet};

use agent_client_protocol as acp;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::wire;

/// Per-session projection state (entity IDs are agent-owned in v2).
#[derive(Default)]
struct SessionState {
    /// ID of the user message inserted by the current prompt.
    user_message_id: String,
    /// ID shared by the agent message chunks of the current message.
    agent_message_id: String,
    /// ID shared by the agent thought chunks of the current message.
    thought_message_id: String,
    /// Stable plan ID (`plan_update` replaces the whole plan with this ID).
    plan_id: String,
    /// Entity IDs that already received their empty-content replay primer.
    primed: HashSet<String>,
    /// Whether the session is currently replaying history (`session/resume`).
    replaying: bool,
}

/// Projects v1 session updates onto v2 `session/update` payloads.
#[derive(Default)]
pub struct Projector {
    sessions: HashMap<String, SessionState>,
    /// Sessions that were closed or deleted on this connection. v2 requires
    /// the agent to stop sending notifications for them, so late updates from
    /// a shutting-down session task are dropped here.
    closed: HashSet<String>,
}

/// A fresh agent-owned entity ID.
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

impl Projector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new foreground turn for `session` and return the ID of the user
    /// message that `session/prompt` must acknowledge.
    pub fn begin_turn(&mut self, session: &str) -> String {
        let state = self.sessions.entry(session.to_string()).or_default();
        state.user_message_id = new_id("msg");
        state.agent_message_id = new_id("msg");
        state.thought_message_id = new_id("msg");
        state.primed.clear();
        state.replaying = false;
        state.user_message_id.clone()
    }

    /// Mark a session as replaying (or done replaying) history. While
    /// replaying, every entity that is streamed as chunks is primed with an
    /// empty-content update first, as v2 requires for replay.
    pub fn set_replaying(&mut self, session: &str, replaying: bool) {
        let state = self.sessions.entry(session.to_string()).or_default();
        state.replaying = replaying;
        state.primed.clear();
        if replaying {
            // Replayed history starts a fresh timeline.
            state.agent_message_id = new_id("msg");
            state.thought_message_id = new_id("msg");
        }
    }

    /// Mark a session as closed and drop its projection state.
    pub fn close(&mut self, session: &str) {
        self.sessions.remove(session);
        self.closed.insert(session.to_string());
    }

    /// Mark a session as active again (`session/new` / `session/resume`).
    pub fn open(&mut self, session: &str) {
        self.closed.remove(session);
        let state = self.sessions.entry(session.to_string()).or_default();
        state.replaying = false;
        state.primed.clear();
    }

    /// Project one v1 session notification onto zero or more v2 updates.
    pub fn project(&mut self, notification: &acp::SessionNotification) -> Vec<Value> {
        let session_id = notification.session_id.0.to_string();
        if self.closed.contains(&session_id) {
            return Vec::new();
        }
        let serialized = serde_json::to_value(&notification.update).unwrap_or(Value::Null);
        let Some(update) = serialized.as_object() else {
            return Vec::new();
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let state = self.sessions.entry(session_id).or_default();
        if state.agent_message_id.is_empty() {
            state.agent_message_id = new_id("msg");
        }
        if state.thought_message_id.is_empty() {
            state.thought_message_id = new_id("msg");
        }
        if state.plan_id.is_empty() {
            state.plan_id = "plan".to_string();
        }

        match kind.as_str() {
            "user_message_chunk" => {
                if state.replaying {
                    // One ID per replayed user message.
                    state.user_message_id = new_id("msg");
                }
                if state.user_message_id.is_empty() {
                    state.user_message_id = new_id("msg");
                }
                vec![json!({
                    "sessionUpdate": "user_message_chunk",
                    "messageId": state.user_message_id,
                    "content": update.get("content").cloned().unwrap_or(Value::Null),
                })]
            }
            "agent_message_chunk" => {
                let id = state.agent_message_id.clone();
                let mut out = Vec::new();
                if state.replaying && state.primed.insert(id.clone()) {
                    out.push(json!({
                        "sessionUpdate": "agent_message",
                        "messageId": id,
                        "content": [],
                    }));
                }
                out.push(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": id,
                    "content": update.get("content").cloned().unwrap_or(Value::Null),
                }));
                out
            }
            "agent_thought_chunk" => {
                let id = state.thought_message_id.clone();
                let mut out = Vec::new();
                if state.replaying && state.primed.insert(id.clone()) {
                    out.push(json!({
                        "sessionUpdate": "agent_thought",
                        "messageId": id,
                        "content": [],
                    }));
                }
                out.push(json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "messageId": id,
                    "content": update.get("content").cloned().unwrap_or(Value::Null),
                }));
                out
            }
            "tool_call" => {
                // Text that follows a tool call belongs to a new agent message.
                state.agent_message_id = new_id("msg");
                let mut out = vec![tool_call_upsert(update)];
                out.extend(terminal_updates(update));
                out
            }
            "tool_call_update" => {
                let mut out = vec![tool_call_upsert(update)];
                out.extend(terminal_updates(update));
                out
            }
            "plan" => vec![json!({
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "items",
                    "planId": state.plan_id,
                    "entries": update.get("entries").cloned().unwrap_or_else(|| json!([])),
                },
            })],
            "available_commands_update" => {
                let commands = update
                    .get("availableCommands")
                    .and_then(Value::as_array)
                    .map(|commands| {
                        commands
                            .iter()
                            .map(|command| wire::command_value(command.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                vec![json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": commands,
                })]
            }
            "config_option_update" => {
                let options = update
                    .get("configOptions")
                    .and_then(Value::as_array)
                    .map(|options| {
                        options
                            .iter()
                            .map(|option| wire::config_option_value(option.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                vec![json!({
                    "sessionUpdate": "config_option_update",
                    "configOptions": options,
                })]
            }
            "session_info_update" => {
                let mut info = update.clone();
                info.insert("sessionUpdate".to_string(), json!("session_info_update"));
                vec![Value::Object(info)]
            }
            // `current_mode_update` is removed in v2 (modes are config options),
            // and the v1-only usage update is not emitted by this agent.
            _ => Vec::new(),
        }
    }
}

/// Convert a v1 `tool_call` / `tool_call_update` payload into a v2
/// `tool_call_update` upsert.
fn tool_call_upsert(update: &Map<String, Value>) -> Value {
    let mut out = update.clone();
    out.insert("sessionUpdate".to_string(), json!("tool_call_update"));
    if let Some(content) = update.get("content") {
        out.insert("content".to_string(), tool_content(content));
    }
    // `terminal_*` v1 metadata becomes real v2 terminal updates.
    if let Some(meta) = update.get("_meta").and_then(Value::as_object) {
        let cleaned: Map<String, Value> = meta
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "terminal_info" | "terminal_output" | "terminal_exit"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if cleaned.is_empty() {
            out.remove("_meta");
        } else {
            out.insert("_meta".to_string(), Value::Object(cleaned));
        }
    }
    Value::Object(out)
}

/// Convert v1 tool-call content items into their v2 shapes.
fn tool_content(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return Value::Null;
    };
    Value::Array(
        items
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                match obj.get("type").and_then(Value::as_str)? {
                    // Standard content blocks are unchanged.
                    "content" => Some(item.clone()),
                    "terminal" => Some(json!({
                        "type": "terminal",
                        "terminalId": obj.get("terminalId").cloned().unwrap_or(Value::Null),
                    })),
                    "diff" => {
                        // v2 has no snippet diff: report the affected file (and
                        // operation) from `changes` and omit `patch`.
                        let path = obj.get("path")?.as_str()?;
                        let old_text = obj
                            .get("oldText")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let operation = if old_text.is_empty() { "add" } else { "modify" };
                        Some(json!({
                            "type": "diff",
                            "changes": [{ "operation": operation, "path": path }],
                        }))
                    }
                    _ => None,
                }
            })
            .collect(),
    )
}

/// Convert v1 `terminal_*` metadata into v2 display-terminal updates.
fn terminal_updates(update: &Map<String, Value>) -> Vec<Value> {
    let Some(meta) = update.get("_meta").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(info) = meta.get("terminal_info") {
        let terminal_id = info.get("terminal_id").cloned().unwrap_or(Value::Null);
        let mut terminal = json!({
            "sessionUpdate": "terminal_update",
            "terminalId": terminal_id,
        });
        if let Some(cwd) = info.get("cwd") {
            terminal["cwd"] = cwd.clone();
        }
        if let Some(title) = update.get("title") {
            terminal["command"] = title.clone();
        }
        out.push(terminal);
    }
    if let Some(output) = meta.get("terminal_output") {
        let data = output
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let encoded = base64::engine::general_purpose::STANDARD.encode(data.as_bytes());
        out.push(json!({
            "sessionUpdate": "terminal_output_chunk",
            "terminalId": output.get("terminal_id").cloned().unwrap_or(Value::Null),
            "data": encoded,
        }));
    }
    if let Some(exit) = meta.get("terminal_exit") {
        out.push(json!({
            "sessionUpdate": "terminal_update",
            "terminalId": exit.get("terminal_id").cloned().unwrap_or(Value::Null),
            "exitStatus": { "exitCode": exit.get("exit_code").cloned().unwrap_or(Value::Null) },
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn sid() -> acp::SessionId {
        acp::SessionId::new("s1")
    }

    fn project(projector: &mut Projector, update: acp::SessionUpdate) -> Vec<Value> {
        projector.project(&acp::SessionNotification::new(sid(), update))
    }

    #[test]
    fn message_chunks_carry_message_ids() {
        let mut projector = Projector::new();
        let user_id = projector.begin_turn("s1");
        assert!(!user_id.is_empty());
        let updates = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new("hello"),
            ))),
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["sessionUpdate"], json!("agent_message_chunk"));
        let id = updates[0]["messageId"].as_str().expect("messageId");
        assert!(id.starts_with("msg_"));

        let updates = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new(" world"),
            ))),
        );
        assert_eq!(updates[0]["messageId"], json!(id));
    }

    #[test]
    fn tool_call_becomes_upsert_and_rotates_agent_message() {
        let mut projector = Projector::new();
        projector.begin_turn("s1");
        let first = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new("before"),
            ))),
        );
        let before_id = first[0]["messageId"].clone();

        let tool = project(
            &mut projector,
            acp::SessionUpdate::ToolCall(
                acp::ToolCall::new("t1", "Read file")
                    .kind(acp::ToolKind::Read)
                    .status(acp::ToolCallStatus::Pending),
            ),
        );
        assert_eq!(tool[0]["sessionUpdate"], json!("tool_call_update"));
        assert_eq!(tool[0]["toolCallId"], json!("t1"));

        let after = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new("after"),
            ))),
        );
        assert_ne!(after[0]["messageId"], before_id);
    }

    #[test]
    fn bash_metadata_becomes_terminal_updates() {
        let mut projector = Projector::new();
        let meta = crate::modes::acp::translate::bash_terminal_output_meta("t1", "hi\n");
        let updates = project(
            &mut projector,
            acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(
                    "t1",
                    acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress),
                )
                .meta(meta),
            ),
        );
        assert_eq!(updates[0]["sessionUpdate"], json!("tool_call_update"));
        assert!(updates[0].get("_meta").is_none());
        let chunk = updates
            .iter()
            .find(|update| update["sessionUpdate"] == json!("terminal_output_chunk"))
            .expect("terminal_output_chunk");
        assert_eq!(chunk["terminalId"], json!("t1"));
        assert_eq!(chunk["data"], json!("aGkK"));
    }

    #[test]
    fn plan_and_config_options_are_rewritten() {
        let mut projector = Projector::new();
        let plan = project(
            &mut projector,
            acp::SessionUpdate::Plan(acp::Plan::new(vec![acp::PlanEntry::new(
                "step",
                acp::PlanEntryPriority::High,
                acp::PlanEntryStatus::Pending,
            )])),
        );
        assert_eq!(plan[0]["sessionUpdate"], json!("plan_update"));
        assert_eq!(plan[0]["plan"]["type"], json!("items"));
        assert_eq!(plan[0]["plan"]["entries"][0]["content"], json!("step"));

        let option = acp::SessionConfigOption::new(
            "thought_level",
            "Thinking",
            acp::SessionConfigKind::Select(acp::SessionConfigSelect::new(
                "low",
                vec![acp::SessionConfigSelectOption::new("low", "low")],
            )),
        );
        let config = project(
            &mut projector,
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(vec![option])),
        );
        assert_eq!(
            config[0]["configOptions"][0]["configId"],
            json!("thought_level")
        );
        assert!(config[0]["configOptions"][0].get("id").is_none());
    }

    #[test]
    fn closed_sessions_stop_emitting_updates() {
        let mut projector = Projector::new();
        projector.begin_turn("s1");
        projector.close("s1");
        let updates = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new("late"),
            ))),
        );
        assert!(updates.is_empty());

        projector.open("s1");
        let updates = project(
            &mut projector,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new("again"),
            ))),
        );
        assert_eq!(updates.len(), 1);
    }

    #[test]
    fn current_mode_update_is_dropped() {
        let mut projector = Projector::new();
        let updates = project(
            &mut projector,
            acp::SessionUpdate::CurrentModeUpdate(acp::CurrentModeUpdate::new("high")),
        );
        assert!(updates.is_empty());
    }
}
