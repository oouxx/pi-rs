#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashMap;

use pi_agent_core::pi_ai_types::{ContentBlock, Message, StopReason, Usage};
use pi_agent_core::types::{AgentMessage, CustomContent};
use serde::Serialize;

use crate::core::messages;
use crate::core::session_manager::{FileEntry, SessionEntry};

pub const SUMMARIZATION_SYSTEM_PROMPT: &str = r#"You are a summarization assistant. Your job is to create concise summaries of coding agent conversations.

When summarizing:
1. Preserve key context: what the user asked, what was done, and what remains
2. Include specific file paths, function names, and code changes
3. Note any errors encountered and how they were resolved
4. Keep the summary focused and avoid unnecessary detail
5. Use bullet points for clarity

Format your summary as:
## Original Request
[What the user asked for]

## Work Done
- [Key actions taken and changes made]

## Current State
- [Where things stand now]

## Important Context
- [Any information needed to continue the work]"#;

#[allow(dead_code)]
const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = r#"The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages."#;

/// Per-model compaction token budgets (TS `CompactionModelOverride`), keyed by
/// `provider/modelId`.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionModelOverride {
    /// Tokens reserved for the prompt and response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_tokens: Option<u64>,
    /// Recent-context tokens to retain (not summarized).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_tokens: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    // Tokens reserved for the LLM's response. Compaction triggers once the
    // context grows within this margin of the window (matches TS default 16384).
    pub reserve_tokens: u64,
    // Whether automatic threshold compaction is enabled (TS `enabled`).
    pub compact_on_threshold: bool,
    // Recent-context tokens to retain (not summarized), matching TS
    // `keepRecentTokens` (default 20000).
    pub keep_recent_tokens: u64,
    // Per-model token budgets, keyed by `provider/modelId`
    // (TS `compaction.modelOverrides`).
    pub model_overrides: Option<HashMap<String, CompactionModelOverride>>,
}

impl CompactionSettings {
    /// These settings with the overrides that apply to one model folded in:
    /// per-model override → ordinary setting → built-in default
    /// (TS `getCompactionTokenSetting`).
    #[must_use]
    pub fn for_model(&self, provider: &str, model_id: &str) -> Self {
        let Some(overrides) = &self.model_overrides else {
            return self.clone();
        };
        let Some(entry) = overrides.get(&format!("{provider}/{model_id}")) else {
            return self.clone();
        };
        Self {
            reserve_tokens: entry.reserve_tokens.unwrap_or(self.reserve_tokens),
            keep_recent_tokens: entry.keep_recent_tokens.unwrap_or(self.keep_recent_tokens),
            ..self.clone()
        }
    }
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            reserve_tokens: 16384,
            compact_on_threshold: true,
            keep_recent_tokens: 20000,
            model_overrides: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionPreparation {
    pub first_kept_entry_id: Option<String>,
    pub messages_to_summarize: Vec<AgentMessage>,
    pub turn_prefix_messages: Vec<AgentMessage>,
    pub is_split_turn: bool,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    pub file_ops: FileOperations,
    pub settings: CompactionSettings,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FileOperations {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_tokens_after: Option<u64>,
    /// Usage reported by the summarization call (TS `CompactionResult.usage`);
    /// also carried through when an extension supplies the compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<CompactionDetails>,
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompactionCutPoint {
    pub turn_start_index: usize,
    pub first_kept_entry_index: usize,
    pub is_split_turn: bool,
}

pub fn should_compact(
    total_tokens: u64,
    context_window: u64,
    settings: &CompactionSettings,
) -> bool {
    if !settings.compact_on_threshold {
        return false;
    }
    // Matches TS `shouldCompact`: contextTokens > contextWindow - reserveTokens.
    let threshold = context_window.saturating_sub(settings.reserve_tokens);
    total_tokens > threshold
}

/// Map a session entry to its contribution to the LLM context, matching TS
/// `sessionEntryToContextMessages`. Entry types that don't contribute context
/// (model changes, thinking-level changes, labels, etc.) produce no messages.
pub fn session_entry_to_context_messages(entry: &SessionEntry) -> Vec<AgentMessage> {
    match entry {
        SessionEntry::Message { message, .. } => match serde_json::from_value(message.clone()) {
            Ok(m) => vec![m],
            Err(_) => Vec::new(),
        },
        SessionEntry::Compaction {
            summary,
            tokens_before,
            timestamp,
            system_message,
            ..
        } => {
            let mut messages = Vec::new();
            if let Some(system_message) = system_message {
                if let Ok(message) = serde_json::from_value::<AgentMessage>(system_message.clone())
                {
                    messages.push(message);
                }
            }
            messages.push(AgentMessage::CompactionSummary {
                summary: summary.clone(),
                tokens_before: *tokens_before,
                timestamp: entry_timestamp_ms(timestamp),
            });
            messages
        }
        SessionEntry::BranchSummary {
            summary,
            from_id,
            timestamp,
            ..
        } => vec![AgentMessage::BranchSummary {
            summary: summary.clone(),
            from_id: from_id.clone(),
            timestamp: entry_timestamp_ms(timestamp),
        }],
        SessionEntry::CustomMessage {
            custom_type,
            content,
            display,
            details,
            timestamp,
            ..
        } => {
            let content = match content {
                serde_json::Value::String(s) => CustomContent::Text(s.clone()),
                other => {
                    CustomContent::Blocks(serde_json::from_value(other.clone()).unwrap_or_default())
                }
            };
            vec![AgentMessage::Custom {
                custom_type: custom_type.clone(),
                content,
                display: *display,
                details: details.clone(),
                timestamp: entry_timestamp_ms(timestamp),
            }]
        }
        // 交接说明：新上下文的第一条用户消息（与压缩摘要同一惯例）。
        SessionEntry::ContextReset {
            note, timestamp, ..
        } => note
            .iter()
            .map(|note| AgentMessage::User {
                content: vec![pi_agent_core::pi_ai_types::ContentBlock::text(format!(
                    "{}\n{note}",
                    crate::core::session_manager::CONTEXT_HANDOFF_PREFIX
                ))],
                timestamp: entry_timestamp_ms(timestamp),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Convert replacement content into typed content blocks; a string becomes one
/// text block (TS content normalization for assistant/toolResult).
fn replacement_content_blocks(
    replacement: &serde_json::Value,
) -> Vec<pi_agent_core::pi_ai_types::ContentBlock> {
    let content = replacement
        .get("content")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if let Some(text) = content.as_str() {
        vec![pi_agent_core::pi_ai_types::ContentBlock::text(text)]
    } else {
        serde_json::from_value(content).unwrap_or_default()
    }
}

/// Apply an append-only context edit to a typed entry's messages
/// (TS `projectContextEntry`, `AgentMessage` form).
pub fn project_entry_context_messages(
    entry: &SessionEntry,
    edit: Option<&SessionEntry>,
) -> Vec<AgentMessage> {
    let messages = session_entry_to_context_messages(entry);
    let Some(SessionEntry::ContextEdit { replacement, .. }) = edit else {
        return messages;
    };
    if replacement.is_null() {
        return Vec::new();
    }
    let blocks = replacement_content_blocks(replacement);
    let custom_text = replacement
        .get("content")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());
    messages
        .into_iter()
        .map(|message| match message {
            AgentMessage::User { timestamp, .. } => AgentMessage::User {
                content: blocks.clone(),
                timestamp,
            },
            AgentMessage::Assistant {
                api,
                provider,
                model,
                usage,
                stop_reason,
                error_message,
                timestamp,
                ..
            } => AgentMessage::Assistant {
                content: blocks.clone(),
                api,
                provider,
                model,
                usage,
                stop_reason,
                error_message,
                timestamp,
            },
            AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                details,
                is_error,
                usage,
                timestamp,
                ..
            } => AgentMessage::ToolResult {
                tool_call_id,
                tool_name,
                content: blocks.clone(),
                details,
                is_error,
                usage,
                timestamp,
            },
            AgentMessage::Custom {
                custom_type,
                display,
                details,
                timestamp,
                ..
            } => AgentMessage::Custom {
                custom_type,
                content: match custom_text.clone() {
                    Some(s) => CustomContent::Text(s),
                    None => CustomContent::Blocks(blocks.clone()),
                },
                display,
                details,
                timestamp,
            },
            other => other,
        })
        .collect()
}

/// Build the finalized, edit-aware typed model context from session entries
/// (compaction-aware; only the newest compaction contributes a summary).
pub(crate) fn build_projected_context_messages(
    file_entries: &[FileEntry],
    by_id: &std::collections::HashMap<String, usize>,
    leaf_id: Option<&str>,
) -> Vec<AgentMessage> {
    let context_entries =
        crate::core::session_manager::build_context_entries_from_file(file_entries, by_id, leaf_id);
    let mut edits: std::collections::HashMap<String, &SessionEntry> =
        std::collections::HashMap::new();
    for entry in &context_entries {
        if let SessionEntry::ContextEdit { target_id, .. } = entry {
            edits.insert(target_id.clone(), entry);
        }
    }
    let mut messages = Vec::new();
    for (index, entry) in context_entries.iter().enumerate() {
        if matches!(entry, SessionEntry::Compaction { .. }) && index > 0 {
            continue;
        }
        messages.extend(project_entry_context_messages(
            entry,
            edits.get(entry.id()).copied(),
        ));
    }
    messages
}

fn entry_timestamp_ms(ts: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|_| chrono::Utc::now().timestamp_millis())
}

fn is_turn_start_msg(msg: &AgentMessage) -> bool {
    matches!(
        msg,
        AgentMessage::User { .. }
            | AgentMessage::BashExecution { .. }
            | AgentMessage::Custom { .. }
            | AgentMessage::BranchSummary { .. }
            | AgentMessage::CompactionSummary { .. }
    )
}

fn is_cut_point_msg(msg: &AgentMessage) -> bool {
    matches!(
        msg,
        AgentMessage::User { .. }
            | AgentMessage::Assistant { .. }
            | AgentMessage::BashExecution { .. }
            | AgentMessage::Custom { .. }
            | AgentMessage::BranchSummary { .. }
            | AgentMessage::CompactionSummary { .. }
    )
}

fn is_turn_start_entry(entry: &SessionEntry) -> bool {
    session_entry_to_context_messages(entry)
        .iter()
        .any(is_turn_start_msg)
}

/// Find the context-visible turn-starting index for the entry at
/// `entry_index`, searching back to `start`. Returns -1 when none is found.
fn find_turn_start_index(entries: &[SessionEntry], entry_index: usize, start: usize) -> i64 {
    for i in (start..=entry_index).rev() {
        if is_turn_start_entry(&entries[i]) {
            return i as i64;
        }
    }
    -1
}

/// Find valid cut points: entry indices whose context-visible messages can be
/// cut at. Never cut at tool results (they must stay with their tool call).
fn find_valid_cut_points(entries: &[SessionEntry], start: usize, end: usize) -> Vec<usize> {
    (start..end)
        .filter(|&i| {
            session_entry_to_context_messages(&entries[i])
                .iter()
                .any(is_cut_point_msg)
        })
        .collect()
}

/// Find the compaction cut point that keeps approximately `keep_recent_tokens`
/// of recent context (matching TS `findCutPoint`).
pub fn find_cut_point(
    entries: &[SessionEntry],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: u64,
) -> CompactionCutPoint {
    let cut_points = find_valid_cut_points(entries, start_index, end_index);

    if cut_points.is_empty() {
        return CompactionCutPoint {
            turn_start_index: 0,
            first_kept_entry_index: start_index,
            is_split_turn: false,
        };
    }

    let mut accumulated_tokens: u64 = 0;
    let mut cut_index = cut_points[0];

    for i in (start_index..end_index).rev() {
        let message_tokens: u64 = session_entry_to_context_messages(&entries[i])
            .iter()
            .map(|m| estimate_agent_messages_tokens(std::slice::from_ref(m)))
            .sum();
        if message_tokens == 0 {
            continue;
        }
        accumulated_tokens += message_tokens;
        if accumulated_tokens >= keep_recent_tokens {
            // Prefer the closest valid cut point at or after this entry. If the
            // trailing tool results exceed the budget by themselves, keep their
            // preceding assistant tool call instead of falling back to the
            // first message (TS #9740).
            if let Some(preferred) = cut_points
                .iter()
                .copied()
                .find(|&candidate| candidate >= i)
                .or_else(|| cut_points.last().copied())
            {
                cut_index = preferred;
            }
            break;
        }
    }

    // Scan backwards from cut_index to include adjacent metadata entries that
    // do not contribute context (matching TS).
    while cut_index > start_index {
        let prev = &entries[cut_index - 1];
        if matches!(prev, SessionEntry::Compaction { .. })
            || !session_entry_to_context_messages(prev).is_empty()
        {
            break;
        }
        cut_index -= 1;
    }

    let cut_entry = &entries[cut_index];
    let starts_turn = is_turn_start_entry(cut_entry);
    let turn_start_index = if starts_turn {
        -1
    } else {
        find_turn_start_index(entries, cut_index, start_index)
    };

    CompactionCutPoint {
        turn_start_index: if turn_start_index < 0 {
            0
        } else {
            turn_start_index as usize
        },
        first_kept_entry_index: cut_index,
        is_split_turn: !starts_turn && turn_start_index >= 0,
    }
}

/// Prepare compaction from session branch entries, matching TS
/// `prepareCompaction`. Returns `None` when compaction is not applicable (the
/// leaf is already a compaction, or there is nothing to summarize).
pub fn prepare_compaction(
    path_entries: &[SessionEntry],
    settings: &CompactionSettings,
) -> Option<CompactionPreparation> {
    if path_entries
        .last()
        .is_some_and(|e| matches!(e, SessionEntry::Compaction { .. }))
    {
        return None;
    }

    let mut prev_compaction_index: i64 = -1;
    for (i, e) in path_entries.iter().enumerate().rev() {
        if matches!(e, SessionEntry::Compaction { .. }) {
            prev_compaction_index = i as i64;
            break;
        }
    }

    let mut previous_summary: Option<String> = None;
    let mut boundary_start = 0usize;
    if prev_compaction_index >= 0 {
        let prev = &path_entries[prev_compaction_index as usize];
        if let SessionEntry::Compaction {
            summary,
            first_kept_entry_id,
            ..
        } = prev
        {
            previous_summary = Some(summary.clone());
            let first_kept_global = path_entries
                .iter()
                .position(|e| e.id() == *first_kept_entry_id);
            boundary_start = match first_kept_global {
                Some(i) => i,
                None => prev_compaction_index as usize + 1,
            };
        }
    }
    let boundary_end = path_entries.len();

    let context_messages: Vec<AgentMessage> = path_entries
        .iter()
        .flat_map(session_entry_to_context_messages)
        .collect();
    let tokens_before = estimate_agent_messages_tokens(&context_messages);

    let cut = find_cut_point(
        path_entries,
        boundary_start,
        boundary_end,
        settings.keep_recent_tokens,
    );

    let first_kept_entry_id = path_entries
        .get(cut.first_kept_entry_index)
        .map(|e| e.id().to_string())?;

    let history_end = if cut.is_split_turn {
        cut.turn_start_index
    } else {
        cut.first_kept_entry_index
    };
    let history_lo = boundary_start.min(history_end);
    let history_hi = history_end.max(boundary_start).min(boundary_end);

    let mut messages_to_summarize: Vec<AgentMessage> = Vec::new();
    for e in &path_entries[history_lo..history_hi] {
        if matches!(e, SessionEntry::Compaction { .. }) {
            continue;
        }
        messages_to_summarize.extend(session_entry_to_context_messages(e));
    }

    let turn_prefix_messages: Vec<AgentMessage> = if cut.is_split_turn {
        path_entries[cut.turn_start_index..cut.first_kept_entry_index]
            .iter()
            .flat_map(session_entry_to_context_messages)
            .collect()
    } else {
        Vec::new()
    };

    if messages_to_summarize.is_empty() && turn_prefix_messages.is_empty() {
        return None;
    }

    let file_ops = extract_file_operations(&messages_to_summarize, None);

    Some(CompactionPreparation {
        first_kept_entry_id: Some(first_kept_entry_id),
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn: cut.is_split_turn,
        tokens_before,
        previous_summary,
        file_ops,
        settings: settings.clone(),
    })
}

fn extract_file_operations(
    messages: &[AgentMessage],
    _prev_compaction_index: Option<usize>,
) -> FileOperations {
    let mut read_files: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut seen_read: HashMap<String, bool> = HashMap::new();
    let mut seen_modified: HashMap<String, bool> = HashMap::new();

    for msg in messages {
        if let AgentMessage::ToolResult {
            tool_name, content, ..
        } = msg
        {
            match tool_name.as_str() {
                "read" => {
                    for block in content {
                        if let ContentBlock::Text { text, .. } = block {
                            for line in text.lines() {
                                if line.starts_with("File: ") {
                                    let path = line.trim_start_matches("File: ").trim();
                                    if seen_read.insert(path.to_string(), true).is_none() {
                                        read_files.push(path.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                "write" | "edit" => {
                    for block in content {
                        if let ContentBlock::Text { text, .. } = block {
                            for line in text.lines() {
                                if line.starts_with("File: ") || line.starts_with("Wrote ") {
                                    let path = line
                                        .trim_start_matches("File: ")
                                        .trim_start_matches("Wrote ")
                                        .trim();
                                    if seen_modified.insert(path.to_string(), true).is_none() {
                                        modified_files.push(path.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    FileOperations {
        read_files,
        modified_files,
    }
}

pub fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    // v0.87.1 `formatFileOperations` uses XML tags so the summarizer can
    // parse the file lists unambiguously.
    let mut sections: Vec<String> = Vec::new();
    if !read_files.is_empty() {
        sections.push(format!(
            "<read-files>\n{}\n</read-files>",
            read_files.join("\n")
        ));
    }
    if !modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", sections.join("\n\n"))
    }
}

pub fn build_summarization_prompt(
    messages: &[AgentMessage],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) -> String {
    let llm_messages = messages::convert_to_llm(messages);
    let conversation_text = serialize_conversation(&llm_messages);

    let mut prompt = String::new();

    if let Some(prev) = previous_summary {
        prompt.push_str(&format!(
            "Previous summary of earlier conversation:\n<previous_summary>\n{}\n</previous_summary>\n\n",
            prev
        ));
    }

    if let Some(instructions) = custom_instructions {
        prompt.push_str(&format!("Focus on: {}\n\n", instructions));
    }

    prompt.push_str(&format!(
        "<conversation>\n{}\n</conversation>\n\nSummarize this conversation, preserving key context, file paths, code changes, and current state.",
        conversation_text
    ));

    prompt
}

/// Build the summarization prompt for a split turn's prefix (matching TS
/// `TURN_PREFIX_SUMMARIZATION_PROMPT`).
pub fn build_turn_prefix_summarization_prompt(messages: &[AgentMessage]) -> String {
    let llm_messages = messages::convert_to_llm(messages);
    let conversation_text = serialize_conversation(&llm_messages);
    // TS #9908: separate the conversation from the instructions with a clear
    // Markdown boundary and use continuation-oriented wording (avoids Fable
    // split-turn summary refusals).
    format!(
        "# Conversation\n{}\n\n# Instructions\n{}",
        conversation_text, TURN_PREFIX_SUMMARIZATION_PROMPT
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
fn messages_to_entries(messages: Vec<AgentMessage>) -> Vec<SessionEntry> {
    let mut previous: Option<String> = None;
    messages
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let id = format!("entry-{}", i);
            let entry = SessionEntry::Message {
                id: id.clone(),
                parent_id: previous.clone(),
                timestamp: format!("t{}", i),
                message: serde_json::to_value(m).unwrap(),
            };
            previous = Some(id);
            entry
        })
        .collect()
}

/// Serialize LLM messages for summarization (v0.87.1
/// `serializeConversation`): labeled sections, tool-call arguments included,
/// and tool results capped at 2000 UTF-16 units with a removed-character
/// marker.
fn serialize_conversation(messages: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for msg in messages {
        match msg {
            Message::User { content, .. } => {
                let text = pi_ai::utils::text::content_text(content, "");
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            // System messages are not part of the conversation summary.
            Message::System { .. } => {}
            Message::Assistant { content, .. } => {
                let mut thinking_parts: Vec<String> = Vec::new();
                let mut tool_calls: Vec<String> = Vec::new();
                for block in content {
                    match block {
                        ContentBlock::Thinking { thinking, .. } => {
                            thinking_parts.push(thinking.clone());
                        }
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } => {
                            let args_str = arguments
                                .as_object()
                                .map(|obj| {
                                    obj.iter()
                                        .map(|(key, value)| {
                                            format!(
                                                "{key}={}",
                                                serde_json::to_string(value).unwrap_or_default()
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                                .unwrap_or_default();
                            tool_calls.push(format!("{name}({args_str})"));
                        }
                        _ => {}
                    }
                }
                if !thinking_parts.is_empty() {
                    parts.push(format!(
                        "[Assistant thinking]: {}",
                        thinking_parts.join("\n")
                    ));
                }
                if content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Text { .. }))
                {
                    parts.push(format!(
                        "[Assistant]: {}",
                        pi_ai::utils::text::content_text(content, "")
                    ));
                }
                if !tool_calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
                }
            }
            Message::ToolResult { content, .. } => {
                let text = pi_ai::utils::text::content_text(content, "");
                if !text.is_empty() {
                    const TOOL_RESULT_MAX_CHARS: usize = 2000;
                    let total = pi_ai::utils::text::utf16_len(&text);
                    let truncated = if total > TOOL_RESULT_MAX_CHARS {
                        format!(
                            "{}\n\n[... {} more characters truncated]",
                            pi_ai::utils::text::truncate_utf16(&text, TOOL_RESULT_MAX_CHARS),
                            total - TOOL_RESULT_MAX_CHARS
                        )
                    } else {
                        text
                    };
                    parts.push(format!("[Tool result]: {truncated}"));
                }
            }
        }
    }
    parts.join("\n\n")
}

pub fn serialize_compaction_summary(summary: &CompactionResult) -> Result<String, String> {
    serde_json::to_string(summary)
        .map_err(|e| format!("Failed to serialize compaction summary: {}", e))
}

pub fn save_compaction_summary(summary: &CompactionResult, file_path: &str) -> Result<(), String> {
    let json_line = serialize_compaction_summary(summary)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file_path)
        .map_err(|e| format!("Failed to open file {}: {}", file_path, e))
        .and_then(|mut file| {
            use std::io::Write;
            writeln!(file, "{}", json_line)
                .map_err(|e| format!("Failed to write to file {}: {}", file_path, e))
        })
}

// ============================================================================
// Token estimation utilities
// ============================================================================

/// TS `estimateTextAndImageContentChars` image constant (4800 chars ≈ 1200 tokens).
const ESTIMATED_IMAGE_CHARS: u64 = 4800;

/// JS `String.length` counts UTF-16 code units.
fn utf16_len(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// TS `estimateTextTokens` / the inlined `Math.ceil(chars / 4)` heuristic.
pub fn estimate_text_tokens(text: &str) -> u64 {
    utf16_len(text).div_ceil(4)
}

/// TS `estimateTextAndImageContentChars`: text blocks count their UTF-16
/// length, image blocks count `ESTIMATED_IMAGE_CHARS` (4800), other blocks 0.
fn content_chars(content: &[ContentBlock]) -> u64 {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => utf16_len(text),
            ContentBlock::Image { .. } => ESTIMATED_IMAGE_CHARS,
            _ => 0,
        })
        .sum()
}

/// TS `estimateTokens(AgentMessage)` — the coding-agent compaction heuristic:
/// per-role character counts divided by 4 (rounded up). Unlike the pi-ai port
/// it operates on `AgentMessage` directly (bash executions and summaries use
/// their raw text; images count as 4800 chars).
pub fn estimate_agent_message_tokens(msg: &AgentMessage) -> u64 {
    let chars: u64 = match msg {
        AgentMessage::User { content, .. } | AgentMessage::ToolResult { content, .. } => {
            content_chars(content)
        }
        AgentMessage::System {
            content,
            sections,
            tools_added,
            ..
        } => {
            let mut chars = match content {
                pi_agent_core::pi_ai_types::SystemContent::Text(t) => utf16_len(t),
                pi_agent_core::pi_ai_types::SystemContent::Blocks(blocks) => content_chars(blocks),
            };
            if let Some(sections) = sections {
                for value in sections.values().flatten() {
                    chars += utf16_len(value);
                }
            }
            if let Some(tools) = tools_added {
                chars += utf16_len(&serde_json::to_string(tools).unwrap_or_default());
            }
            chars
        }
        AgentMessage::Custom { content, .. } => match content {
            CustomContent::Text(text) => utf16_len(text),
            CustomContent::Blocks(blocks) => content_chars(blocks),
        },
        AgentMessage::Assistant { content, .. } => content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text, .. } => utf16_len(text),
                ContentBlock::Thinking { thinking, .. } => utf16_len(thinking),
                ContentBlock::ToolCall {
                    name, arguments, ..
                } => {
                    utf16_len(name)
                        + utf16_len(
                            &serde_json::to_string(arguments)
                                .unwrap_or_else(|_| "undefined".into()),
                        )
                }
                _ => 0,
            })
            .sum(),
        AgentMessage::BashExecution {
            command, output, ..
        } => utf16_len(command) + utf16_len(output),
        AgentMessage::BranchSummary { summary, .. }
        | AgentMessage::CompactionSummary { summary, .. } => utf16_len(summary),
    };
    chars.div_ceil(4)
}

/// Estimate tokens for a list of `AgentMessage`s (TS `estimateTokens` map+sum).
pub fn estimate_agent_messages_tokens(messages: &[AgentMessage]) -> u64 {
    messages.iter().map(estimate_agent_message_tokens).sum()
}

/// TS `calculateContextTokens(usage)`: use the native `totalTokens` field
/// when present, else fall back to the sum of the components.
pub fn calculate_context_tokens_from_usage(usage: &Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input + usage.output + usage.cache_read + usage.cache_write
    }
}

/// TS `ContextUsageEstimate` result of `estimateContextTokens`.
pub struct ContextUsageEstimate {
    pub tokens: u64,
    pub usage_tokens: u64,
    pub trailing_tokens: u64,
    pub last_usage_index: Option<usize>,
}

/// TS `getAssistantUsageInfo`: last assistant message with valid usage.
/// Skips aborted / error / all-zero-usage messages, which carry no usable
/// usage data.
fn get_last_assistant_usage_info(messages: &[AgentMessage]) -> Option<(usize, u64)> {
    for (i, msg) in messages.iter().enumerate().rev() {
        if let AgentMessage::Assistant {
            usage, stop_reason, ..
        } = msg
        {
            if matches!(
                stop_reason,
                Some(StopReason::Aborted) | Some(StopReason::Error)
            ) {
                continue;
            }
            let context_tokens = calculate_context_tokens_from_usage(usage);
            if context_tokens > 0 {
                return Some((i, context_tokens));
            }
        }
    }
    None
}

/// TS `estimateContextTokens(messages)`: use the last valid assistant usage
/// as the base (actual LLM-reported tokens) and estimate only the trailing
/// messages after it. If no assistant usage exists, estimate everything.
/// The last assistant usage reflects the real context size, so this is far
/// more accurate than re-estimating the whole transcript from scratch.
pub fn estimate_context_tokens(messages: &[AgentMessage]) -> ContextUsageEstimate {
    if let Some((idx, usage_tokens)) = get_last_assistant_usage_info(messages) {
        let trailing = &messages[idx + 1..];
        let trailing_tokens = estimate_agent_messages_tokens(trailing);
        ContextUsageEstimate {
            tokens: usage_tokens + trailing_tokens,
            usage_tokens,
            trailing_tokens,
            last_usage_index: Some(idx),
        }
    } else {
        let tokens = estimate_agent_messages_tokens(messages);
        ContextUsageEstimate {
            tokens,
            usage_tokens: 0,
            trailing_tokens: tokens,
            last_usage_index: None,
        }
    }
}

/// Context token count used by the automatic threshold trigger, matching TS
/// `_checkCompaction` Case 3.
///
/// TS prefers the provider-reported usage of the just-finished assistant message
/// (`calculateContextTokens(assistantMessage.usage)`) as the real context size
/// and only falls back to `estimateContextTokens(messages)` when that message
/// errored or carried zero usage. Using the chars/4 estimate unconditionally
/// (the previous pi-rs behavior) fires threshold compaction at a different point
/// than the original.
pub fn compaction_trigger_tokens(messages: &[AgentMessage]) -> u64 {
    let direct = messages.iter().rev().find_map(|m| match m {
        AgentMessage::Assistant {
            usage, stop_reason, ..
        } => Some((
            stop_reason.clone(),
            calculate_context_tokens_from_usage(usage),
        )),
        _ => None,
    });
    match direct {
        Some((stop_reason, tokens)) if stop_reason != Some(StopReason::Error) && tokens > 0 => {
            tokens
        }
        _ => estimate_context_tokens(messages).tokens,
    }
}

// ============================================================================
// Message extraction from session entries
// ============================================================================

/// Extract an AgentMessage from a session entry, if the entry is a message type.
pub fn get_message_from_entry(
    entry: &crate::core::session_manager::SessionEntry,
) -> Option<pi_agent_core::types::AgentMessage> {
    match entry {
        crate::core::session_manager::SessionEntry::Message { message, .. } => {
            serde_json::from_value(message.clone()).ok()
        }
        _ => None,
    }
}

// ============================================================================
// Branch summarization
// ============================================================================

/// Collect entries for branch summary generation.
/// Returns the messages that should be summarized for a branch.
pub fn collect_entries_for_branch_summary(
    entries: &[crate::core::session_manager::SessionEntry],
    from_id: &str,
) -> Vec<crate::core::session_manager::SessionEntry> {
    let mut collected = Vec::new();
    let mut found_from = false;

    for entry in entries {
        if entry.id() == from_id {
            found_from = true;
        }
        if found_from {
            collected.push(entry.clone());
        }
    }

    collected
}

/// Build a summarization prompt for branch summary generation.
pub fn build_branch_summary_prompt(
    entries: &[crate::core::session_manager::SessionEntry],
    from_id: &str,
) -> String {
    let collected = collect_entries_for_branch_summary(entries, from_id);
    let messages: Vec<pi_agent_core::types::AgentMessage> = collected
        .iter()
        .filter_map(get_message_from_entry)
        .collect();

    let llm_messages = crate::core::messages::convert_to_llm(&messages);
    let conversation_text = serialize_conversation(&llm_messages);

    format!(
        r#"Summarize the following conversation branch, focusing on:
1. What was the original request?
2. What work was done?
3. What files were changed?
4. What is the current state?

<conversation>
{}
</conversation>

Provide a concise branch summary."#,
        conversation_text
    )
}

// ============================================================================
// File operation utilities
// ============================================================================

/// Compute file lists from a set of messages, separating read and modified files.
pub fn compute_file_lists(
    messages: &[pi_agent_core::types::AgentMessage],
) -> (Vec<String>, Vec<String>) {
    let mut read_files: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut seen_read: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut seen_modified: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();

    for msg in messages {
        if let pi_agent_core::types::AgentMessage::ToolResult {
            tool_name, content, ..
        } = msg
        {
            match tool_name.as_str() {
                "read" => {
                    for block in content {
                        if let pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } = block {
                            for line in text.lines() {
                                if line.starts_with("File: ") {
                                    let path = line.trim_start_matches("File: ").trim();
                                    if seen_read.insert(path.to_string(), true).is_none() {
                                        read_files.push(path.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                "write" | "edit" => {
                    for block in content {
                        if let pi_agent_core::pi_ai_types::ContentBlock::Text { text, .. } = block {
                            for line in text.lines() {
                                if line.starts_with("File: ") || line.starts_with("Wrote ") {
                                    let path = line
                                        .trim_start_matches("File: ")
                                        .trim_start_matches("Wrote ")
                                        .trim();
                                    if seen_modified.insert(path.to_string(), true).is_none() {
                                        modified_files.push(path.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    (read_files, modified_files)
}

/// Create file operations from a list of read and modified files.
pub fn create_file_ops(read_files: &[String], modified_files: &[String]) -> FileOperations {
    FileOperations {
        read_files: read_files.to_vec(),
        modified_files: modified_files.to_vec(),
    }
}

/// Extract file operations from a single message.
pub fn extract_file_ops_from_message(msg: &pi_agent_core::types::AgentMessage) -> FileOperations {
    let (read_files, modified_files) = compute_file_lists(std::slice::from_ref(msg));
    FileOperations {
        read_files,
        modified_files,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn test_should_compact() {
        let settings = CompactionSettings::default(); // reserve_tokens = 16384
                                                      // threshold = 100_000 - 16_384 = 83_616
        assert!(should_compact(90_000, 100_000, &settings));
        assert!(!should_compact(80_000, 100_000, &settings));
    }

    #[test]
    fn test_should_compact_disabled() {
        let settings = CompactionSettings {
            compact_on_threshold: false,
            ..Default::default()
        };
        assert!(!should_compact(99999, 100000, &settings));
    }

    #[test]
    fn test_find_cut_point_respects_token_budget() {
        let entries = messages_to_entries(vec![
            AgentMessage::User {
                content: vec![ContentBlock::text("hello")],
                timestamp: 1,
            },
            AgentMessage::Assistant {
                content: vec![ContentBlock::text("hi")],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Default::default(),
                stop_reason: None,
                error_message: None,
                timestamp: 2,
            },
            AgentMessage::User {
                content: vec![ContentBlock::text("do something")],
                timestamp: 3,
            },
            AgentMessage::Assistant {
                content: vec![ContentBlock::text("done")],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Default::default(),
                stop_reason: None,
                error_message: None,
                timestamp: 4,
            },
        ]);

        // Small budget cuts into the history (keeps only the recent part).
        let cut = find_cut_point(&entries, 0, entries.len(), 2);
        assert_eq!(cut.first_kept_entry_index, 2);
        assert!(!cut.is_split_turn);

        // Huge budget keeps everything.
        let cut = find_cut_point(&entries, 0, entries.len(), u64::MAX);
        assert_eq!(cut.first_kept_entry_index, 0);
        assert!(!cut.is_split_turn);
    }

    /// The split-turn summary prompt separates the conversation from the
    /// instructions and uses continuation-oriented wording (TS #9908: Fable
    /// refuses summaries that read as a fresh request).
    #[test]
    fn build_turn_prefix_summarization_prompt_separates_the_conversation() {
        let prompt = build_turn_prefix_summarization_prompt(&[AgentMessage::User {
            content: vec![ContentBlock::text("keep going")],
            timestamp: 1,
        }]);
        let (conversation, instructions) = prompt
            .split_once("\n\n# Instructions\n")
            .expect("a clear Markdown boundary separates the two parts");
        assert!(
            conversation.starts_with("# Conversation\n"),
            "the conversation comes first: {conversation:?}"
        );
        assert!(
            conversation.contains("keep going"),
            "the conversation content is included"
        );
        assert!(
            instructions.contains("Only summarize information explicitly present above"),
            "continuation-oriented instructions follow: {instructions:?}"
        );
    }

    /// Per-model budgets win over the ordinary settings, and a partial override
    /// keeps the ordinary value for the other field
    /// (TS `getCompactionTokenSetting` precedence).
    #[test]
    fn test_compaction_settings_resolve_per_model() {
        let settings = CompactionSettings {
            reserve_tokens: 16384,
            compact_on_threshold: true,
            keep_recent_tokens: 20000,
            model_overrides: Some(std::collections::HashMap::from([(
                "anthropic/claude-sonnet-5".to_string(),
                CompactionModelOverride {
                    reserve_tokens: Some(4096),
                    keep_recent_tokens: None,
                },
            )])),
        };

        let resolved = settings.for_model("anthropic", "claude-sonnet-5");
        assert_eq!(resolved.reserve_tokens, 4096, "override wins");
        assert_eq!(
            resolved.keep_recent_tokens, 20000,
            "an unset override field keeps the ordinary setting"
        );

        let other = settings.for_model("openai", "gpt-5.5");
        assert_eq!(other.reserve_tokens, 16384);
        assert_eq!(other.keep_recent_tokens, 20000);
    }

    /// When the trailing tool results alone exceed the keep budget, the cut
    /// keeps their preceding turn instead of falling back to the first message
    /// (TS #9740 `findCutPoint`'s `?? cutPoints[last]`).
    #[test]
    fn test_find_cut_point_falls_back_to_the_latest_cut_point() {
        let entries = messages_to_entries(vec![
            AgentMessage::User {
                content: vec![ContentBlock::text("a")],
                timestamp: 1,
            },
            AgentMessage::Assistant {
                content: vec![ContentBlock::text("ok")],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Default::default(),
                stop_reason: None,
                error_message: None,
                timestamp: 2,
            },
            AgentMessage::ToolResult {
                tool_call_id: "call-1".into(),
                tool_name: "read".into(),
                content: vec![ContentBlock::text("x".repeat(4000))],
                details: serde_json::json!({}),
                is_error: false,
                usage: None,
                timestamp: 3,
            },
        ]);

        // The budget is exceeded by the tool result alone, at an index past
        // every valid cut point.
        let cut = find_cut_point(&entries, 0, entries.len(), 5);
        assert_eq!(
            cut.first_kept_entry_index, 1,
            "keep the assistant tool call that precedes the oversized result"
        );
    }

    #[test]
    fn test_format_file_operations() {
        let result = format_file_operations(
            &["/path/a.rs".to_string()],
            &["/path/b.rs".to_string(), "/path/c.rs".to_string()],
        );
        assert!(result.contains("<read-files>"));
        assert!(result.contains("/path/a.rs"));
        assert!(result.contains("<modified-files>"));
        assert!(result.contains("/path/b.rs"));
    }

    #[test]
    fn test_build_summarization_prompt() {
        let messages = vec![AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 1,
        }];
        let prompt = build_summarization_prompt(&messages, None, None);
        assert!(prompt.contains("<conversation>"));
        assert!(prompt.contains("hello"));
    }

    #[test]
    fn test_build_summarization_prompt_with_previous() {
        let messages = vec![AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 1,
        }];
        let prompt = build_summarization_prompt(&messages, Some("previous summary"), None);
        assert!(prompt.contains("previous summary"));
    }

    #[test]
    fn test_serialize_compaction_summary() {
        let result = CompactionResult {
            summary: "test summary".into(),
            first_kept_entry_id: "entry-5".into(),
            tokens_before: 10000,
            estimated_tokens_after: None,
            usage: None,
            details: Some(CompactionDetails {
                read_files: vec!["/a.rs".into()],
                modified_files: vec!["/b.rs".into()],
            }),
        };
        let json = serialize_compaction_summary(&result).unwrap();
        assert!(json.contains("test summary"));
        assert!(json.contains("entry-5"));
    }

    #[test]
    fn test_save_compaction_summary() {
        let result = CompactionResult {
            summary: "test".into(),
            first_kept_entry_id: "entry-1".into(),
            tokens_before: 5000,
            estimated_tokens_after: None,
            usage: None,
            details: Some(CompactionDetails::default()),
        };
        let path = "/tmp/test_compaction_summary.jsonl";
        let _ = std::fs::remove_file(path);
        save_compaction_summary(&result, path).unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains("test"));
        std::fs::remove_file(path).ok();
    }

    // ============================================================
    // Token estimation
    // ============================================================

    #[test]
    fn test_estimate_text_tokens_empty() {
        assert_eq!(estimate_text_tokens(""), 0);
    }

    #[test]
    fn test_estimate_text_tokens_english() {
        // ceil(11 / 4) = 3 (TS `estimateTextTokens`).
        assert_eq!(estimate_text_tokens("Hello world"), 3);
    }

    #[test]
    fn test_estimate_text_tokens_cjk() {
        // Plain UTF-16 length / 4 rounded up — CJK has no special weighting
        // (TS `Math.ceil(chars / 4)`).
        assert_eq!(estimate_text_tokens("你好世界这是一条测试消息"), 3); // 12 chars / 4
    }

    #[test]
    fn test_estimate_agent_message_tokens_matches_ts_chars_heuristic() {
        use pi_agent_core::types::AgentMessage;

        // User text: 11 chars → ceil(11/4) = 3.
        let user = AgentMessage::User {
            content: vec![ContentBlock::text("hello world")],
            timestamp: 1,
        };
        assert_eq!(estimate_agent_message_tokens(&user), 3);

        // Image blocks count as 4800 chars → 1200 tokens (TS
        // `ESTIMATED_IMAGE_CHARS`).
        let with_image = AgentMessage::User {
            content: vec![ContentBlock::Image {
                data: "x".into(),
                mime_type: "image/png".into(),
            }],
            timestamp: 1,
        };
        assert_eq!(estimate_agent_message_tokens(&with_image), 1200);

        // Bash executions use raw command + output chars: 8 + 4 = 12 → 3.
        let bash = AgentMessage::BashExecution {
            command: "echo abc".into(),
            output: "abc\n".into(),
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            timestamp: 1,
            exclude_from_context: None,
        };
        assert_eq!(estimate_agent_message_tokens(&bash), 3);

        // Summaries count only the summary text: 5 chars → ceil(5/4) = 2.
        let summary = AgentMessage::BranchSummary {
            summary: "hello".into(),
            from_id: "a".into(),
            timestamp: 1,
        };
        assert_eq!(estimate_agent_message_tokens(&summary), 2);
    }

    // ============================================================
    // File operations
    // ============================================================

    #[test]
    fn test_compute_file_lists_empty() {
        let (read, modified) = compute_file_lists(&[]);
        assert!(read.is_empty());
        assert!(modified.is_empty());
    }

    #[test]
    fn test_create_file_ops() {
        let ops = create_file_ops(&["/a.rs".into()], &["/b.rs".into()]);
        assert_eq!(ops.read_files.len(), 1);
        assert_eq!(ops.modified_files.len(), 1);
    }

    #[test]
    fn test_extract_file_ops_from_message_no_tool() {
        let msg = pi_agent_core::types::AgentMessage::User {
            content: vec![],
            timestamp: 1000,
        };
        let ops = extract_file_ops_from_message(&msg);
        assert!(ops.read_files.is_empty());
        assert!(ops.modified_files.is_empty());
    }

    // ============================================================
    // Branch summarization
    // ============================================================

    #[test]
    fn test_collect_entries_for_branch_summary() {
        use crate::core::session_manager::SessionEntry;
        let entries = vec![
            SessionEntry::Message {
                id: "1".into(),
                parent_id: None,
                timestamp: "t1".into(),
                message: serde_json::json!({"role": "user", "content": "hello"}),
            },
            SessionEntry::Message {
                id: "2".into(),
                parent_id: Some("1".into()),
                timestamp: "t2".into(),
                message: serde_json::json!({"role": "assistant", "content": "world"}),
            },
        ];
        let collected = collect_entries_for_branch_summary(&entries, "1");
        assert_eq!(collected.len(), 2);
    }

    #[test]
    fn test_get_message_from_entry() {
        use crate::core::session_manager::SessionEntry;
        let entry = SessionEntry::Message {
            id: "1".into(),
            parent_id: None,
            timestamp: "t1".into(),
            message: serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hello"}], "timestamp": 1000}),
        };
        let msg = get_message_from_entry(&entry);
        assert!(msg.is_some());
    }

    #[test]
    fn test_get_message_from_entry_non_message() {
        use crate::core::session_manager::SessionEntry;
        let entry = SessionEntry::ThinkingLevelChange {
            id: "1".into(),
            parent_id: None,
            timestamp: "t1".into(),
            thinking_level: "medium".into(),
        };
        let msg = get_message_from_entry(&entry);
        assert!(msg.is_none());
    }
}

// ============================================================
// prepareCompaction
// ============================================================

#[test]
fn test_prepare_compaction_basic() {
    let entries = messages_to_entries(vec![
        AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 1,
        },
        AgentMessage::Assistant {
            content: vec![ContentBlock::text("hi")],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Default::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 2,
        },
        AgentMessage::User {
            content: vec![ContentBlock::text("do something")],
            timestamp: 3,
        },
        AgentMessage::Assistant {
            content: vec![ContentBlock::text("done")],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Default::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 4,
        },
    ]);

    let settings = CompactionSettings {
        keep_recent_tokens: 2,
        ..Default::default()
    };
    let prep = prepare_compaction(&entries, &settings).expect("should prepare");
    assert_eq!(prep.first_kept_entry_id.as_deref(), Some("entry-2"));
    assert_eq!(prep.messages_to_summarize.len(), 2);
    assert!(prep.previous_summary.is_none());
}

#[test]
fn test_prepare_compaction_with_previous_summary() {
    let entries = vec![
        SessionEntry::Message {
            id: "entry-0".into(),
            parent_id: None,
            timestamp: "t0".into(),
            message: serde_json::to_value(AgentMessage::User {
                content: vec![ContentBlock::text(
                    "first user message with plenty of context",
                )],
                timestamp: 1,
            })
            .unwrap(),
        },
        SessionEntry::Message {
            id: "entry-1".into(),
            parent_id: Some("entry-0".into()),
            timestamp: "t1".into(),
            message: serde_json::to_value(AgentMessage::Assistant {
                content: vec![ContentBlock::text("first assistant reply too")],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Default::default(),
                stop_reason: None,
                error_message: None,
                timestamp: 2,
            })
            .unwrap(),
        },
        SessionEntry::Compaction {
            id: "entry-c".into(),
            parent_id: Some("entry-1".into()),
            timestamp: "t2".into(),
            summary: "Previous summary text".into(),
            first_kept_entry_id: "entry-0".into(),
            tokens_before: 10000,
            details: None,
            usage: None,
            from_hook: None,
            system_message: None,
        },
        SessionEntry::Message {
            id: "entry-2".into(),
            parent_id: Some("entry-c".into()),
            timestamp: "t3".into(),
            message: serde_json::to_value(AgentMessage::User {
                content: vec![ContentBlock::text("new user msg")],
                timestamp: 4,
            })
            .unwrap(),
        },
        SessionEntry::Message {
            id: "entry-3".into(),
            parent_id: Some("entry-2".into()),
            timestamp: "t4".into(),
            message: serde_json::to_value(AgentMessage::Assistant {
                content: vec![ContentBlock::text("new assistant msg")],
                api: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                usage: Default::default(),
                stop_reason: None,
                error_message: None,
                timestamp: 5,
            })
            .unwrap(),
        },
    ];

    let settings = CompactionSettings {
        keep_recent_tokens: 2,
        ..Default::default()
    };
    let prep = prepare_compaction(&entries, &settings).expect("should prepare");
    assert_eq!(
        prep.previous_summary.as_deref(),
        Some("Previous summary text")
    );
    assert!(!prep.messages_to_summarize.is_empty());
    assert!(prep.first_kept_entry_id.is_some());
}

#[test]
fn test_prepare_compaction_nothing_to_compact() {
    // Tiny conversation and a huge budget means nothing falls outside the
    // keepRecentTokens window, so there is nothing to summarize.
    let entries = messages_to_entries(vec![
        AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 1,
        },
        AgentMessage::Assistant {
            content: vec![ContentBlock::text("hi")],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Default::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 2,
        },
    ]);

    let settings = CompactionSettings {
        keep_recent_tokens: 1_000_000,
        ..Default::default()
    };
    assert!(prepare_compaction(&entries, &settings).is_none());
}

#[test]
fn test_prepare_compaction_returns_none_when_leaf_is_compaction() {
    let mut entries = messages_to_entries(vec![AgentMessage::User {
        content: vec![ContentBlock::text("hello")],
        timestamp: 1,
    }]);
    entries.push(SessionEntry::Compaction {
        id: "entry-c".into(),
        parent_id: Some("entry-0".into()),
        timestamp: "t1".into(),
        summary: "summary".into(),
        first_kept_entry_id: "entry-0".into(),
        tokens_before: 5,
        details: None,
        usage: None,
        from_hook: None,
        system_message: None,
    });

    let settings = CompactionSettings::default();
    assert!(prepare_compaction(&entries, &settings).is_none());
}

#[test]
fn test_summarization_prompt_excludes_excluded_bash() {
    // Bash executions marked exclude_from_context are dropped at LLM conversion,
    // so they must not leak into the summarization prompt.
    let messages = vec![
        AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 1,
        },
        AgentMessage::BashExecution {
            command: "secret".into(),
            output: "TOP_SECRET_OUTPUT".into(),
            exit_code: Some(0),
            timestamp: 2,
            exclude_from_context: Some(true),
            cancelled: false,
            truncated: false,
            full_output_path: None,
        },
        AgentMessage::User {
            content: vec![ContentBlock::text("do something")],
            timestamp: 3,
        },
    ];
    let prompt = build_summarization_prompt(&messages, None, None);
    assert!(!prompt.contains("TOP_SECRET_OUTPUT"));
}

// ============================================================
// findCutPoint edge cases
// ============================================================

#[test]
fn test_find_cut_point_empty() {
    let entries: Vec<SessionEntry> = vec![];
    let cut = find_cut_point(&entries, 0, entries.len(), 5);
    assert_eq!(cut.first_kept_entry_index, 0);
    assert!(!cut.is_split_turn);
}

#[test]
fn test_find_cut_point_treats_branch_summary_as_turn_start() {
    let entries = messages_to_entries(vec![
        AgentMessage::BranchSummary {
            summary: "branch summary".into(),
            from_id: "entry-0".into(),
            timestamp: 1,
        },
        AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 2,
        },
        AgentMessage::Assistant {
            content: vec![ContentBlock::text("hi")],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Default::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 3,
        },
        AgentMessage::User {
            content: vec![ContentBlock::text("do something")],
            timestamp: 4,
        },
        AgentMessage::Assistant {
            content: vec![ContentBlock::text("done")],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Default::default(),
            stop_reason: None,
            error_message: None,
            timestamp: 5,
        },
    ]);

    // Small budget cuts before the last user turn, keeping the branch summary
    // plus the recent tail.
    let cut = find_cut_point(&entries, 0, entries.len(), 2);
    assert_eq!(cut.first_kept_entry_index, 3);
    assert!(!cut.is_split_turn);
}

// ============================================================
// estimate_agent_messages_tokens
// ============================================================

#[test]
fn test_estimate_agent_messages_tokens_empty() {
    let tokens = estimate_agent_messages_tokens(&[]);
    assert_eq!(tokens, 0);
}

#[test]
fn test_estimate_agent_messages_tokens_basic() {
    let messages = vec![AgentMessage::User {
        content: vec![ContentBlock::text("hello world")],
        timestamp: 1,
    }];
    let tokens = estimate_agent_messages_tokens(&messages);
    assert!(tokens > 0);
}

// ============================================================
// estimate_context_tokens (TS estimateContextTokens)
// ============================================================

#[cfg(test)]
fn assistant_with_usage(total_tokens: u64, stop_reason: Option<StopReason>) -> AgentMessage {
    AgentMessage::Assistant {
        content: vec![ContentBlock::text("hi")],
        api: "test".into(),
        provider: "test".into(),
        model: "test".into(),
        usage: Usage {
            total_tokens,
            ..Default::default()
        },
        stop_reason,
        error_message: None,
        timestamp: 2,
    }
}

/// TS `estimateContextTokens` uses the last valid assistant usage as the
/// base and estimates only the trailing messages after it.
#[test]
fn test_estimate_context_tokens_uses_last_assistant_usage_as_base() {
    let messages = vec![
        AgentMessage::User {
            content: vec![ContentBlock::text("hello world")],
            timestamp: 1,
        },
        assistant_with_usage(1000, Some(StopReason::Stop)),
        AgentMessage::User {
            content: vec![ContentBlock::text("trailing text")],
            timestamp: 3,
        },
    ];
    let est = estimate_context_tokens(&messages);
    // Base is the actual usage (1000), not a re-estimate of the whole
    // transcript; only the trailing user message is estimated.
    assert_eq!(est.usage_tokens, 1000);
    assert_eq!(est.last_usage_index, Some(1));
    assert!(est.trailing_tokens > 0);
    assert_eq!(est.tokens, 1000 + est.trailing_tokens);
}

/// TS `getAssistantUsageInfo` skips aborted / error assistant messages, so
/// they are not used as the usage base.
#[test]
fn test_estimate_context_tokens_skips_aborted_assistant() {
    let messages = vec![
        assistant_with_usage(1000, Some(StopReason::Aborted)),
        AgentMessage::User {
            content: vec![ContentBlock::text("hello")],
            timestamp: 3,
        },
    ];
    let est = estimate_context_tokens(&messages);
    assert_eq!(est.last_usage_index, None);
    assert_eq!(est.usage_tokens, 0);
    // No valid usage → everything is estimated.
    assert_eq!(est.tokens, est.trailing_tokens);
}

/// TS `getAssistantUsageInfo` skips all-zero usage messages.
#[test]
fn test_estimate_context_tokens_skips_zero_usage() {
    let messages = vec![assistant_with_usage(0, Some(StopReason::Stop))];
    let est = estimate_context_tokens(&messages);
    assert_eq!(est.last_usage_index, None);
    assert_eq!(est.usage_tokens, 0);
}

/// TS `calculateContextTokens` falls back to the component sum when
/// `totalTokens` is absent (0).
#[test]
fn test_estimate_context_tokens_falls_back_to_component_sum() {
    let messages = vec![AgentMessage::Assistant {
        content: vec![ContentBlock::text("hi")],
        api: "test".into(),
        provider: "test".into(),
        model: "test".into(),
        usage: Usage {
            input: 300,
            output: 200,
            cache_read: 100,
            cache_write: 50,
            total_tokens: 0,
            ..Default::default()
        },
        stop_reason: Some(StopReason::Stop),
        error_message: None,
        timestamp: 2,
    }];
    let est = estimate_context_tokens(&messages);
    assert_eq!(est.usage_tokens, 300 + 200 + 100 + 50);
    assert_eq!(est.last_usage_index, Some(0));
}

/// TS `_checkCompaction` Case 3: a successful assistant message with usage uses
/// the provider-reported token count directly (not a chars/4 re-estimate), so
/// the threshold fires based on the real context size.
#[test]
fn test_compaction_trigger_tokens_prefers_provider_usage() {
    // Tiny transcript: the chars/4 estimate is far below the reported usage.
    let messages = vec![
        AgentMessage::User {
            content: vec![ContentBlock::text("hi")],
            timestamp: 1,
        },
        assistant_with_usage(90_000, Some(StopReason::Stop)),
    ];
    assert_eq!(compaction_trigger_tokens(&messages), 90_000);
    let settings = CompactionSettings::default(); // reserve_tokens 16384
    assert!(should_compact(
        compaction_trigger_tokens(&messages),
        100_000,
        &settings
    ));
}

/// TS `_checkCompaction` Case 3 fallback: an errored or zero-usage assistant
/// message carries no usable usage, so the estimate is used instead.
#[test]
fn test_compaction_trigger_tokens_falls_back_for_error_or_zero_usage() {
    let error = vec![assistant_with_usage(0, Some(StopReason::Error))];
    assert_eq!(
        compaction_trigger_tokens(&error),
        estimate_context_tokens(&error).tokens
    );
    let zero = vec![assistant_with_usage(0, Some(StopReason::Stop))];
    assert_eq!(
        compaction_trigger_tokens(&zero),
        estimate_context_tokens(&zero).tokens
    );
}

/// Without any assistant message the trigger falls back to the whole-transcript
/// estimate.
#[test]
fn test_compaction_trigger_tokens_estimate_without_assistant() {
    let messages = vec![AgentMessage::User {
        content: vec![ContentBlock::text("hello world")],
        timestamp: 1,
    }];
    assert_eq!(
        compaction_trigger_tokens(&messages),
        estimate_agent_messages_tokens(&messages)
    );
}
