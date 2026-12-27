use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

use crate::config;

pub const CURRENT_SESSION_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub version: Option<u32>,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "parentSession")]
    pub parent_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    #[serde(rename = "parentSession")]
    pub parent_session: Option<String>,
}

/// Outcome of a fork (TS `AgentSessionRuntime.fork()` returns
/// `{ cancelled, selectedText? }`).
#[derive(Debug, Clone, Default)]
pub struct ForkOutcome {
    /// True when an extension's `session_before_fork` handler cancelled it.
    pub cancelled: bool,
    /// Path of the branch session file (absent when cancelled).
    pub path: Option<String>,
    /// Text of the user message that was forked *before* (TS `selectedText`),
    /// so the caller can put it back into the editor.
    pub selected_text: Option<String>,
}

/// context reset 交接说明在新上下文里的消息前缀（与压缩摘要的
/// `[Compaction Summary (...)]` 同一惯例）。
pub const CONTEXT_HANDOFF_PREFIX: &str = "[Context Handoff]";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
// `rename_all` only renames enum variants; session fields are camelCase in
// the TS format (`parentId`, `firstKeptEntryId`, ...). The snake_case aliases
// keep sessions written by older Rust builds readable.
#[serde(rename_all_fields = "camelCase")]
pub enum SessionEntry {
    #[serde(rename = "message")]
    Message {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        message: serde_json::Value,
    },
    /// Arbitrary usage category recorded on the branch, such as `cache_warm`
    /// (TS `UsageEntry`). Contributes to footer totals but not to model
    /// context.
    #[serde(rename = "usage")]
    Usage {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        /// Usage category, e.g. `cache_warm`.
        kind: String,
        provider: String,
        model: String,
        usage: pi_agent_core::pi_ai_types::Usage,
        /// Optional human-readable qualifier for usage notices.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    #[serde(rename = "thinking_level_change")]
    ThinkingLevelChange {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "thinking_level")]
        thinking_level: String,
    },
    #[serde(rename = "model_change")]
    ModelChange {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        provider: String,
        #[serde(alias = "model_id")]
        model_id: String,
    },
    #[serde(rename = "compaction")]
    Compaction {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        summary: String,
        #[serde(alias = "first_kept_entry_id")]
        first_kept_entry_id: String,
        #[serde(alias = "tokens_before")]
        tokens_before: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<serde_json::Value>,
        #[serde(alias = "from_hook", skip_serializing_if = "Option::is_none")]
        from_hook: Option<bool>,
        /// Complete prompt and tool state at this compaction boundary
        /// (TS `CompactionEntry.systemMessage`).
        #[serde(
            alias = "system_message",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        system_message: Option<serde_json::Value>,
    },
    #[serde(rename = "branch_summary")]
    BranchSummary {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "from_id")]
        from_id: String,
        summary: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<serde_json::Value>,
        #[serde(alias = "from_hook", skip_serializing_if = "Option::is_none")]
        from_hook: Option<bool>,
    },
    #[serde(rename = "custom")]
    Custom {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "custom_type")]
        custom_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<serde_json::Value>,
    },
    #[serde(rename = "custom_message")]
    CustomMessage {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "custom_type")]
        custom_type: String,
        content: serde_json::Value,
        display: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
    /// Append-only change to one earlier entry's contribution to model context
    /// (TS `ContextEditEntry`). `replacement: null` omits the target from model
    /// context; a value replaces only its content.
    #[serde(rename = "context_edit")]
    ContextEdit {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "target_id")]
        target_id: String,
        #[serde(default)]
        replacement: serde_json::Value,
    },
    /// 上下文边界：其之前的内容不再进入模型上下文（pi-rs 扩展，见
    /// DEVIATIONS.md）。`note` 是交接说明，作为新上下文的第一条用户消息。
    #[serde(rename = "context_reset")]
    ContextReset {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    #[serde(rename = "label")]
    Label {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(alias = "target_id")]
        target_id: String,
        label: Option<String>,
    },
    #[serde(rename = "session_info")]
    SessionInfo {
        id: String,
        #[serde(alias = "parent_id")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

impl SessionEntry {
    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message { id, .. }
            | SessionEntry::Usage { id, .. }
            | SessionEntry::ThinkingLevelChange { id, .. }
            | SessionEntry::ModelChange { id, .. }
            | SessionEntry::Compaction { id, .. }
            | SessionEntry::BranchSummary { id, .. }
            | SessionEntry::Custom { id, .. }
            | SessionEntry::CustomMessage { id, .. }
            | SessionEntry::ContextEdit { id, .. }
            | SessionEntry::ContextReset { id, .. }
            | SessionEntry::Label { id, .. }
            | SessionEntry::SessionInfo { id, .. } => id,
        }
    }

    pub fn parent_id(&self) -> Option<&str> {
        match self {
            SessionEntry::Message { parent_id, .. }
            | SessionEntry::Usage { parent_id, .. }
            | SessionEntry::ThinkingLevelChange { parent_id, .. }
            | SessionEntry::ModelChange { parent_id, .. }
            | SessionEntry::Compaction { parent_id, .. }
            | SessionEntry::BranchSummary { parent_id, .. }
            | SessionEntry::Custom { parent_id, .. }
            | SessionEntry::CustomMessage { parent_id, .. }
            | SessionEntry::ContextEdit { parent_id, .. }
            | SessionEntry::ContextReset { parent_id, .. }
            | SessionEntry::Label { parent_id, .. }
            | SessionEntry::SessionInfo { parent_id, .. } => parent_id.as_deref(),
        }
    }

    pub fn timestamp(&self) -> &str {
        match self {
            SessionEntry::Message { timestamp, .. }
            | SessionEntry::Usage { timestamp, .. }
            | SessionEntry::ThinkingLevelChange { timestamp, .. }
            | SessionEntry::ModelChange { timestamp, .. }
            | SessionEntry::Compaction { timestamp, .. }
            | SessionEntry::BranchSummary { timestamp, .. }
            | SessionEntry::Custom { timestamp, .. }
            | SessionEntry::CustomMessage { timestamp, .. }
            | SessionEntry::ContextEdit { timestamp, .. }
            | SessionEntry::ContextReset { timestamp, .. }
            | SessionEntry::Label { timestamp, .. }
            | SessionEntry::SessionInfo { timestamp, .. } => timestamp,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub messages: Vec<serde_json::Value>,
    pub thinking_level: String,
    pub model: Option<ModelInfo>,
}

/// One projected contribution to model context (TS `ProjectedSessionEntry`).
/// The same raw entry can be omitted from, or content-replaced in, the model
/// context by a later append-only context edit.
#[derive(Debug, Clone)]
pub struct ProjectedSessionEntry {
    /// Raw append-only entry that owns this projected contribution.
    pub source_entry: SessionEntry,
    /// Model-visible messages after context edits. Empty for state-only entries
    /// and omissions.
    pub messages: Vec<serde_json::Value>,
}

/// Provenance-preserving, compaction-aware model context (TS `SessionProjection`).
#[derive(Debug, Clone)]
pub struct SessionProjection {
    pub entries: Vec<ProjectedSessionEntry>,
    pub messages: Vec<serde_json::Value>,
    pub thinking_level: String,
    pub model: Option<ModelInfo>,
}

#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub provider: String,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub parent_session_path: Option<String>,
    pub created: DateTime<Utc>,
    pub modified: DateTime<Utc>,
    pub message_count: usize,
    pub first_message: String,
    pub all_messages_text: String,
}

#[derive(Debug, Clone)]
pub struct SessionTreeNode {
    pub entry: SessionEntry,
    pub children: Vec<SessionTreeNode>,
    pub label: Option<String>,
    pub label_timestamp: Option<String>,
}

fn create_session_id() -> String {
    Uuid::now_v7().to_string()
}

fn generate_id(existing: &HashMap<String, usize>) -> String {
    let mut id = create_session_id();
    while existing.contains_key(&id) {
        id = create_session_id();
    }
    id
}

pub fn derive_short_session_id() -> String {
    let uuid = Uuid::now_v7();
    let hex = uuid.to_string();
    // Take the last segment of the UUID (after last '-') as short ID
    hex.rsplit('-').next().unwrap_or(&hex[..8]).to_string()
}

fn assert_valid_session_id(id: &str) {
    if id.is_empty() {
        panic!("Session ID must not be empty");
    }
}

#[derive(Debug, Clone)]
// Entries live in one contiguous vector and are never duplicated. Boxing the
// large variant would trade that locality for an allocation per history item.
#[allow(clippy::large_enum_variant)]
pub(crate) enum FileEntry {
    Header(SessionHeader),
    Entry(SessionEntry),
    /// Raw JSON that couldn't be parsed as a SessionEntry (e.g. v1 format).
    /// Stored for migration purposes.
    RawJson(serde_json::Value),
}

impl FileEntry {
    fn as_entry(&self) -> Option<&SessionEntry> {
        match self {
            FileEntry::Entry(entry) => Some(entry),
            FileEntry::Header(_) | FileEntry::RawJson(_) => None,
        }
    }
}

/// Resolve an entry id through the id -> file-entry index.
fn lookup_entry<'a>(
    file_entries: &'a [FileEntry],
    by_id: &HashMap<String, usize>,
    id: &str,
) -> Option<&'a SessionEntry> {
    by_id
        .get(id)
        .and_then(|index| file_entries.get(*index))
        .and_then(FileEntry::as_entry)
}

#[allow(private_interfaces)]
pub(crate) fn load_entries_from_file(file_path: &Path) -> Vec<FileEntry> {
    if !file_path.exists() {
        return Vec::new();
    }

    let file = match fs::File::open(file_path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let reader = std::io::BufReader::new(file);
    let mut entries = Vec::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if val.get("type").and_then(|v| v.as_str()) == Some("session") {
                if let Ok(header) = serde_json::from_value::<SessionHeader>(val) {
                    entries.push(FileEntry::Header(header));
                    continue;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    continue;
                };
                if let Ok(entry) = serde_json::from_value::<SessionEntry>(val) {
                    entries.push(FileEntry::Entry(entry));
                } else {
                    let Ok(raw) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        continue;
                    };
                    entries.push(FileEntry::RawJson(raw));
                }
                continue;
            }
            if let Ok(entry) = serde_json::from_value::<SessionEntry>(val) {
                entries.push(FileEntry::Entry(entry));
            } else {
                // Store as raw JSON for migration purposes (e.g. v1 format).
                let Ok(raw) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    continue;
                };
                entries.push(FileEntry::RawJson(raw));
            }
        }
    }

    // Validate session header: first entry must be a valid session header with a string id.
    // This matches TS loadEntriesFromFile behavior.
    if entries.is_empty() {
        return entries;
    }
    match &entries[0] {
        FileEntry::Header(h) => {
            if h.entry_type != "session" || h.id.is_empty() {
                return Vec::new();
            }
        }
        _ => {
            return Vec::new();
        }
    }

    entries
}

/// Validate that a session file is valid by checking the first 512 bytes.
/// Returns true if the file starts with a valid session header.
pub fn is_valid_session_file(file_path: &Path) -> bool {
    if !file_path.exists() {
        return false;
    }

    // Read the first 512 bytes to validate the header
    let mut buf = [0u8; 512];
    let mut file = match fs::File::open(file_path) {
        Ok(f) => f,
        Err(_) => return false,
    };

    use std::io::Read;
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };

    if n == 0 {
        return false;
    }

    let head = &buf[..n];
    let head_str = match std::str::from_utf8(head) {
        Ok(s) => s,
        Err(_) => return false,
    };

    // Find the first line (header)
    let first_line = head_str.lines().next().unwrap_or("");
    if first_line.is_empty() {
        return false;
    }

    // Parse the first line as JSON and check for session type
    match serde_json::from_str::<serde_json::Value>(first_line) {
        Ok(val) => val.get("type").and_then(|v| v.as_str()) == Some("session"),
        Err(_) => false,
    }
}

// ============================================================================
// Version migration: v1 → v2 → v3
// ============================================================================

/// Migrate a session file from v1 to the current version (v3).
/// Returns the migrated entries, or the original entries if no migration was needed.
#[allow(private_interfaces)]
pub fn migrate_session_file(file_path: &Path) -> Result<Vec<FileEntry>, String> {
    let entries = load_entries_from_file(file_path);
    if entries.is_empty() {
        return Ok(entries);
    }

    let header = match entries.first() {
        Some(FileEntry::Header(h)) => h,
        _ => return Ok(entries), // No header, can't determine version
    };

    let version = header.version.unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return Ok(entries); // Already at current version
    }

    let mut migrated = entries.clone();

    if version < 2 {
        migrated = migrate_v1_to_v2(migrated, file_path)?;
    }

    if version < 3 {
        migrated = migrate_v2_to_v3(migrated, file_path)?;
    }

    // Update the header version
    if let Some(FileEntry::Header(ref mut h)) = migrated.first_mut() {
        h.version = Some(CURRENT_SESSION_VERSION);
    }

    // Write the migrated entries back to the file
    let mut f = fs::File::create(file_path).map_err(|e| e.to_string())?;
    for entry in &migrated {
        let line = match entry {
            FileEntry::Header(h) => serde_json::to_string(&h).unwrap_or_default(),
            FileEntry::Entry(e) => serde_json::to_string(&e).unwrap_or_default(),
            FileEntry::RawJson(v) => serde_json::to_string(&v).unwrap_or_default(),
        };
        writeln!(f, "{}", line).map_err(|e| e.to_string())?;
    }

    Ok(migrated)
}

/// Migrate entries to current version in-place.
/// Returns true if migration was performed.
fn migrate_entries_to_current(entries: &mut Vec<FileEntry>) -> bool {
    let header = entries.iter().find_map(|e| match e {
        FileEntry::Header(h) => Some(h),
        _ => None,
    });
    let version = header.map(|h| h.version.unwrap_or(1)).unwrap_or(1);

    if version >= CURRENT_SESSION_VERSION {
        return false;
    }

    // We need to clone to pass to migration functions
    let mut migrated = entries.clone();

    if version < 2 {
        // migrate_v1_to_v2 takes a file path, but we just need the entries
        if let Ok(m) = migrate_v1_to_v2(std::mem::take(&mut migrated), Path::new("")) {
            migrated = m;
        }
    }

    if version < 3 {
        if let Ok(m) = migrate_v2_to_v3(std::mem::take(&mut migrated), Path::new("")) {
            migrated = m;
        }
    }

    // Update the header version
    if let Some(FileEntry::Header(ref mut h)) = migrated.first_mut() {
        h.version = Some(CURRENT_SESSION_VERSION);
    }

    *entries = migrated;
    true
}

/// Migrate from v1 to v2 format.
/// v1 → v2 changes:
/// - Add `version` field to header if missing
/// - Ensure all entries have `id` and `parent_id` fields
/// - Convert old-style message entries to the new format
fn migrate_v1_to_v2(entries: Vec<FileEntry>, _file_path: &Path) -> Result<Vec<FileEntry>, String> {
    let mut migrated: Vec<FileEntry> = Vec::new();
    let mut last_id: Option<String> = None;

    for entry in entries {
        match entry {
            FileEntry::Header(mut h) => {
                if h.version.is_none() {
                    h.version = Some(2);
                }
                migrated.push(FileEntry::Header(h));
            }
            FileEntry::Entry(e) => {
                // In v1, entries may not have id/parent_id. Generate them if missing.
                let id = if e.id().is_empty() {
                    generate_id_for_migration(&migrated)
                } else {
                    e.id().to_string()
                };

                let parent_id = e
                    .parent_id()
                    .map(|s| s.to_string())
                    .or_else(|| last_id.clone());

                // Reconstruct the entry with proper id/parent_id
                let migrated_entry = add_ids_to_entry(e, &id, parent_id);
                last_id = Some(id);
                migrated.push(FileEntry::Entry(migrated_entry));
            }
            FileEntry::RawJson(val) => {
                // Convert raw JSON to a proper SessionEntry with generated IDs
                let id = generate_id_for_migration(&migrated);
                let parent_id = last_id.clone();
                let timestamp = val
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        // Use current time if no timestamp
                        Utc::now().to_rfc3339()
                    });

                // Determine the entry type from the raw JSON
                let entry_type = val
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("message");
                let migrated_entry = match entry_type {
                    "message" => {
                        let message = val
                            .get("message")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        SessionEntry::Message {
                            id: id.clone(),
                            parent_id,
                            timestamp,
                            message,
                        }
                    }
                    "thinking_level_change" => {
                        let thinking_level = val
                            .get("thinking_level")
                            .and_then(|v| v.as_str())
                            .unwrap_or("off")
                            .to_string();
                        SessionEntry::ThinkingLevelChange {
                            id: id.clone(),
                            parent_id,
                            timestamp,
                            thinking_level,
                        }
                    }
                    "model_change" => {
                        let provider = val
                            .get("provider")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let model_id = val
                            .get("model_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        SessionEntry::ModelChange {
                            id: id.clone(),
                            parent_id,
                            timestamp,
                            provider,
                            model_id,
                        }
                    }
                    _ => {
                        // Default to custom entry for unknown types
                        let custom_type = entry_type.to_string();
                        SessionEntry::Custom {
                            id: id.clone(),
                            parent_id,
                            timestamp,
                            custom_type,
                            data: Some(val),
                        }
                    }
                };

                last_id = Some(id);
                migrated.push(FileEntry::Entry(migrated_entry));
            }
        }
    }

    Ok(migrated)
}

/// Migrate from v2 to v3 format.
/// v2 → v3 changes:
/// - Add `timestamp` field to entries that are missing it
/// - Normalize entry types to match the current SessionEntry enum
fn migrate_v2_to_v3(entries: Vec<FileEntry>, _file_path: &Path) -> Result<Vec<FileEntry>, String> {
    let mut migrated: Vec<FileEntry> = Vec::new();

    for entry in entries {
        match entry {
            FileEntry::Header(mut h) => {
                h.version = Some(3);
                migrated.push(FileEntry::Header(h));
            }
            FileEntry::Entry(e) => {
                // In v2, entries should already have id/parent_id.
                // Ensure timestamp is present.
                let timestamp = e.timestamp();
                if timestamp.is_empty() {
                    // Generate a timestamp if missing
                    let new_ts = Utc::now().to_rfc3339();
                    let migrated_entry = set_timestamp_on_entry(e, &new_ts);
                    migrated.push(FileEntry::Entry(migrated_entry));
                } else {
                    migrated.push(FileEntry::Entry(e));
                }
            }
            FileEntry::RawJson(val) => {
                // Pass through raw JSON entries; they'll be handled by v1→v2 migration
                migrated.push(FileEntry::RawJson(val));
            }
        }
    }

    Ok(migrated)
}

/// Generate a unique ID for migration purposes.
fn generate_id_for_migration(entries: &[FileEntry]) -> String {
    let existing: std::collections::HashSet<String> = entries
        .iter()
        .filter_map(|e| match e {
            FileEntry::Entry(entry) => Some(entry.id().to_string()),
            FileEntry::Header(_) | FileEntry::RawJson(_) => None,
        })
        .collect();

    let mut id = create_session_id();
    while existing.contains(&id) {
        id = create_session_id();
    }
    id
}

/// Add id and parent_id to an entry, preserving all other fields.
fn add_ids_to_entry(entry: SessionEntry, id: &str, parent_id: Option<String>) -> SessionEntry {
    let timestamp = if entry.timestamp().is_empty() {
        Utc::now().to_rfc3339()
    } else {
        entry.timestamp().to_string()
    };

    match entry {
        SessionEntry::Message { message, .. } => SessionEntry::Message {
            id: id.to_string(),
            parent_id,
            timestamp,
            message,
        },
        SessionEntry::Usage {
            kind,
            provider,
            model,
            usage,
            note,
            ..
        } => SessionEntry::Usage {
            id: id.to_string(),
            parent_id,
            timestamp,
            kind,
            provider,
            model,
            usage,
            note,
        },
        SessionEntry::ThinkingLevelChange { thinking_level, .. } => {
            SessionEntry::ThinkingLevelChange {
                id: id.to_string(),
                parent_id,
                timestamp,
                thinking_level,
            }
        }
        SessionEntry::ModelChange {
            provider, model_id, ..
        } => SessionEntry::ModelChange {
            id: id.to_string(),
            parent_id,
            timestamp,
            provider,
            model_id,
        },
        SessionEntry::Compaction {
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
            system_message,
            ..
        } => SessionEntry::Compaction {
            id: id.to_string(),
            parent_id,
            timestamp,
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
            system_message,
        },
        SessionEntry::BranchSummary {
            from_id,
            summary,
            details,
            usage,
            from_hook,
            ..
        } => SessionEntry::BranchSummary {
            id: id.to_string(),
            parent_id,
            timestamp,
            from_id,
            summary,
            details,
            usage,
            from_hook,
        },
        SessionEntry::Custom {
            custom_type, data, ..
        } => SessionEntry::Custom {
            id: id.to_string(),
            parent_id,
            timestamp,
            custom_type,
            data,
        },
        SessionEntry::CustomMessage {
            custom_type,
            content,
            display,
            details,
            ..
        } => SessionEntry::CustomMessage {
            id: id.to_string(),
            parent_id,
            timestamp,
            custom_type,
            content,
            display,
            details,
        },
        SessionEntry::Label {
            target_id, label, ..
        } => SessionEntry::Label {
            id: id.to_string(),
            parent_id,
            timestamp,
            target_id,
            label,
        },
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => SessionEntry::ContextEdit {
            id: id.to_string(),
            parent_id,
            timestamp,
            target_id,
            replacement,
        },
        SessionEntry::ContextReset { note, .. } => SessionEntry::ContextReset {
            id: id.to_string(),
            parent_id,
            timestamp,
            note,
        },
        SessionEntry::SessionInfo { name, .. } => SessionEntry::SessionInfo {
            id: id.to_string(),
            parent_id,
            timestamp,
            name,
        },
    }
}

/// Set the timestamp on an entry, preserving all other fields.
fn set_timestamp_on_entry(entry: SessionEntry, timestamp: &str) -> SessionEntry {
    let ts = timestamp.to_string();
    match entry {
        SessionEntry::Message {
            id,
            parent_id,
            message,
            ..
        } => SessionEntry::Message {
            id,
            parent_id,
            timestamp: ts,
            message,
        },
        SessionEntry::Usage {
            id,
            parent_id,
            kind,
            provider,
            model,
            usage,
            note,
            ..
        } => SessionEntry::Usage {
            id,
            parent_id,
            timestamp: ts,
            kind,
            provider,
            model,
            usage,
            note,
        },
        SessionEntry::ThinkingLevelChange {
            id,
            parent_id,
            thinking_level,
            ..
        } => SessionEntry::ThinkingLevelChange {
            id,
            parent_id,
            timestamp: ts,
            thinking_level,
        },
        SessionEntry::ModelChange {
            id,
            parent_id,
            provider,
            model_id,
            ..
        } => SessionEntry::ModelChange {
            id,
            parent_id,
            timestamp: ts,
            provider,
            model_id,
        },
        SessionEntry::Compaction {
            id,
            parent_id,
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
            system_message,
            ..
        } => SessionEntry::Compaction {
            id,
            parent_id,
            timestamp: ts,
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
            system_message,
        },
        SessionEntry::BranchSummary {
            id,
            parent_id,
            from_id,
            summary,
            details,
            usage,
            from_hook,
            ..
        } => SessionEntry::BranchSummary {
            id,
            parent_id,
            timestamp: ts,
            from_id,
            summary,
            details,
            usage,
            from_hook,
        },
        SessionEntry::ContextEdit {
            id,
            parent_id,
            target_id,
            replacement,
            ..
        } => SessionEntry::ContextEdit {
            id,
            parent_id,
            timestamp: ts,
            target_id,
            replacement,
        },
        SessionEntry::ContextReset {
            id,
            parent_id,
            note,
            ..
        } => SessionEntry::ContextReset {
            id,
            parent_id,
            timestamp: ts,
            note,
        },
        SessionEntry::Custom {
            id,
            parent_id,
            custom_type,
            data,
            ..
        } => SessionEntry::Custom {
            id,
            parent_id,
            timestamp: ts,
            custom_type,
            data,
        },
        SessionEntry::CustomMessage {
            id,
            parent_id,
            custom_type,
            content,
            display,
            details,
            ..
        } => SessionEntry::CustomMessage {
            id,
            parent_id,
            timestamp: ts,
            custom_type,
            content,
            display,
            details,
        },
        SessionEntry::Label {
            id,
            parent_id,
            target_id,
            label,
            ..
        } => SessionEntry::Label {
            id,
            parent_id,
            timestamp: ts,
            target_id,
            label,
        },
        SessionEntry::SessionInfo {
            id,
            parent_id,
            name,
            ..
        } => SessionEntry::SessionInfo {
            id,
            parent_id,
            timestamp: ts,
            name,
        },
    }
}

/// Build a path from leaf to root using the id -> file-entry index.
fn build_session_path<'a>(
    file_entries: &'a [FileEntry],
    by_id: &HashMap<String, usize>,
    leaf_id: Option<&str>,
) -> Vec<&'a SessionEntry> {
    // Match TS buildSessionPath behavior:
    // - None (TS undefined) → use last entry
    // - Some(id) → use that entry
    // - If entry not found → return empty vec
    let leaf = match leaf_id {
        Some(lid) => lookup_entry(file_entries, by_id, lid),
        None => file_entries.iter().rev().find_map(FileEntry::as_entry),
    };

    let leaf = match leaf {
        Some(l) => l,
        None => return Vec::new(),
    };

    let mut path: Vec<&SessionEntry> = Vec::new();
    let mut current = Some(leaf);
    while let Some(entry) = current {
        path.push(entry);
        current = entry
            .parent_id()
            .and_then(|pid| lookup_entry(file_entries, by_id, pid));
    }
    path.reverse();
    path
}

fn is_system_message_entry(entry: &SessionEntry) -> bool {
    matches!(
        entry,
        SessionEntry::Message { message, .. }
            if message.get("role").and_then(|role| role.as_str()) == Some("system")
    )
}

/// Build the compaction-aware entry list for context/rendering.
/// Uses tree traversal from current leaf.
/// Handles compaction: entries before the first_kept_entry_id are replaced
/// by the compaction summary entry.
pub(crate) fn build_context_entries_from_file(
    file_entries: &[FileEntry],
    by_id: &HashMap<String, usize>,
    leaf_id: Option<&str>,
) -> Vec<SessionEntry> {
    let path: Vec<&SessionEntry> = build_session_path(file_entries, by_id, leaf_id);

    // 最后一个上下文边界（压缩摘要或 context reset）之前的东西全部出上下文。
    // 两者取最新的那一个：reset 之后的压缩照常生效，压缩之后又 reset 也会把
    // 旧摘要一并丢弃。
    let boundary = path
        .iter()
        .enumerate()
        .rev()
        .find(|(_, e)| {
            matches!(
                e,
                SessionEntry::Compaction { .. } | SessionEntry::ContextReset { .. }
            )
        })
        .map(|(index, entry)| (index, *entry));

    let (boundary_idx, compaction) = match boundary {
        Some(found) => found,
        None => return path.into_iter().cloned().collect(),
    };

    // reset 边界：丢弃它之前的一切（包括更早的压缩摘要），只留它自身与
    // 它之后的条目。交接说明由 reset 条目自己投影成一条用户消息。
    if matches!(compaction, SessionEntry::ContextReset { .. }) {
        let mut context_entries: Vec<SessionEntry> = Vec::with_capacity(path.len() - boundary_idx);
        context_entries.push(path[boundary_idx].clone());
        context_entries.extend(path[boundary_idx + 1..].iter().map(|e| (*e).clone()));
        return context_entries;
    }

    let compaction_id = compaction.id();
    let compaction_idx = path.iter().position(|e| e.id() == compaction_id);

    let compaction_idx = match compaction_idx {
        Some(i) => i,
        None => return path.into_iter().cloned().collect(),
    };

    let first_kept = match compaction {
        SessionEntry::Compaction {
            first_kept_entry_id,
            ..
        } => first_kept_entry_id.as_str(),
        _ => return path.into_iter().cloned().collect(),
    };

    let mut context_entries: Vec<SessionEntry> = Vec::new();
    context_entries.push((*compaction).clone());

    let mut found_first_kept = false;
    for entry in &path[..compaction_idx] {
        if entry.id() == first_kept {
            found_first_kept = true;
        }
        if found_first_kept && !is_system_message_entry(entry) {
            context_entries.push((*entry).clone());
        }
    }

    for entry in &path[compaction_idx + 1..] {
        context_entries.push((*entry).clone());
    }

    context_entries
}

/// Convert a single session entry into model-visible JSON messages, before any
/// context edits.
fn session_entry_to_value_messages(entry: &SessionEntry) -> Vec<serde_json::Value> {
    match entry {
        SessionEntry::Message { message, .. } => vec![message.clone()],
        SessionEntry::Compaction {
            summary,
            tokens_before,
            system_message,
            ..
        } => {
            let mut messages = Vec::new();
            if let Some(system_message) = system_message {
                messages.push(system_message.clone());
            }
            messages.push(serde_json::json!({
                "role": "user",
                "content": format!(
                    "[Compaction Summary ({} tokens before)]\n{}",
                    tokens_before, summary
                ),
            }));
            messages
        }
        SessionEntry::BranchSummary { summary, .. } => vec![serde_json::json!({
            "role": "user",
            "content": format!("[Branch Summary]\n{}", summary),
        })],
        SessionEntry::CustomMessage { content, .. } => vec![serde_json::json!({
            "role": "user",
            "content": content,
        })],
        // 交接说明作为新上下文的第一条用户消息（与压缩摘要同一惯例）。
        SessionEntry::ContextReset {
            note, timestamp, ..
        } => note
            .iter()
            .map(|note| {
                serde_json::json!({
                    "role": "user",
                    "content": format!("{CONTEXT_HANDOFF_PREFIX}\n{note}"),
                    "timestamp": DateTime::parse_from_rfc3339(timestamp)
                        .map(|dt| dt.timestamp_millis())
                        .unwrap_or(0),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Apply an append-only context edit to an entry's projected messages
/// (TS `projectContextEntry`).
fn project_context_entry(
    entry: &SessionEntry,
    edit: Option<&SessionEntry>,
) -> Vec<serde_json::Value> {
    let messages = session_entry_to_value_messages(entry);
    let Some(SessionEntry::ContextEdit { replacement, .. }) = edit else {
        return messages;
    };
    if replacement.is_null() {
        return Vec::new();
    }
    let replacement_content = replacement
        .get("content")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    messages
        .into_iter()
        .map(|mut message| {
            let role = message
                .get("role")
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string();
            if role != "user" && role != "assistant" && role != "toolResult" && role != "custom" {
                return message;
            }
            let content = if (role == "assistant" || role == "toolResult")
                && replacement_content.is_string()
            {
                serde_json::json!([{
                    "type": "text",
                    "text": replacement_content.as_str().unwrap_or_default(),
                }])
            } else {
                replacement_content.clone()
            };
            if let Some(obj) = message.as_object_mut() {
                obj.insert("content".to_string(), content);
            }
            message
        })
        .collect()
}

/// Thinking level / model from the session path (TS `getSessionContextSettings`).
fn session_context_settings(path: &[&SessionEntry]) -> (String, Option<ModelInfo>) {
    let mut thinking_level = "off".to_string();
    let mut model: Option<ModelInfo> = None;
    for entry in path {
        match entry {
            SessionEntry::ThinkingLevelChange {
                thinking_level: tl, ..
            } => {
                thinking_level = tl.clone();
            }
            SessionEntry::ModelChange {
                provider, model_id, ..
            } => {
                model = Some(ModelInfo {
                    provider: provider.clone(),
                    model_id: model_id.clone(),
                });
            }
            _ => {}
        }
    }
    (thinking_level, model)
}

/// Build provenance-preserving, compaction-aware model context
/// (TS `buildSessionProjection`).
pub(crate) fn build_session_projection_from_file(
    file_entries: &[FileEntry],
    by_id: &HashMap<String, usize>,
    leaf_id: Option<&str>,
) -> SessionProjection {
    if !file_entries.iter().any(|entry| entry.as_entry().is_some()) {
        return SessionProjection {
            entries: Vec::new(),
            messages: Vec::new(),
            thinking_level: "off".to_string(),
            model: None,
        };
    }

    let path = build_session_path(file_entries, by_id, leaf_id);
    let (thinking_level, model) = session_context_settings(&path);

    let context_entries = build_context_entries_from_file(file_entries, by_id, leaf_id);

    // The latest edit targeting an entry wins (append-only).
    let mut edits: HashMap<String, &SessionEntry> = HashMap::new();
    for entry in &context_entries {
        if let SessionEntry::ContextEdit { target_id, .. } = entry {
            edits.insert(target_id.clone(), entry);
        }
    }

    let projected_entries: Vec<ProjectedSessionEntry> = context_entries
        .iter()
        .enumerate()
        .map(|(index, source_entry)| {
            // Only the newest compaction at index zero contributes a checkpoint
            // and summary; an older retained compaction entry does not.
            let messages = if matches!(source_entry, SessionEntry::Compaction { .. }) && index > 0 {
                Vec::new()
            } else {
                project_context_entry(source_entry, edits.get(source_entry.id()).copied())
            };
            ProjectedSessionEntry {
                source_entry: source_entry.clone(),
                messages,
            }
        })
        .collect();

    let messages = projected_entries
        .iter()
        .flat_map(|entry| entry.messages.clone())
        .collect();

    SessionProjection {
        entries: projected_entries,
        messages,
        thinking_level,
        model,
    }
}

pub(crate) fn build_session_context_from_file(
    file_entries: &[FileEntry],
    by_id: &HashMap<String, usize>,
    leaf_id: Option<&str>,
) -> SessionContext {
    let projection = build_session_projection_from_file(file_entries, by_id, leaf_id);
    SessionContext {
        messages: projection.messages,
        thinking_level: projection.thinking_level,
        model: projection.model,
    }
}

/// Adapt the public owned-entry API to the internal file-order index.
fn public_entries_to_file_index(
    entries: &[SessionEntry],
    by_id: &HashMap<String, SessionEntry>,
) -> (Vec<FileEntry>, HashMap<String, usize>) {
    let mut file_entries = Vec::with_capacity(entries.len());
    let mut index = HashMap::with_capacity(entries.len());
    for entry in entries {
        let position = file_entries.len();
        if by_id.contains_key(entry.id()) {
            index.insert(entry.id().to_string(), position);
        }
        file_entries.push(FileEntry::Entry(entry.clone()));
    }
    (file_entries, index)
}

/// Build the active, compaction-aware session entry list from owned entries.
///
/// This is the public entry-point kept for callers that already have a
/// `SessionEntry` slice. `SessionManager` itself uses the index-based variant
/// so it never duplicates its history.
pub fn build_context_entries(
    entries: &[SessionEntry],
    by_id: &HashMap<String, SessionEntry>,
    leaf_id: Option<&str>,
) -> Vec<SessionEntry> {
    let (file_entries, index) = public_entries_to_file_index(entries, by_id);
    build_context_entries_from_file(&file_entries, &index, leaf_id)
}

/// Build a provenance-preserving model projection from owned entries.
pub fn build_session_projection(
    entries: &[SessionEntry],
    by_id: &HashMap<String, SessionEntry>,
    leaf_id: Option<&str>,
) -> SessionProjection {
    let (file_entries, index) = public_entries_to_file_index(entries, by_id);
    build_session_projection_from_file(&file_entries, &index, leaf_id)
}

/// Build the finalized model context from owned entries (TS
/// `buildSessionContext`).
pub fn build_session_context(
    entries: &[SessionEntry],
    by_id: &HashMap<String, SessionEntry>,
    leaf_id: Option<&str>,
) -> SessionContext {
    let (file_entries, index) = public_entries_to_file_index(entries, by_id);
    build_session_context_from_file(&file_entries, &index, leaf_id)
}

/// Read-only interface for session data access.
/// Matches the TS `ReadonlySessionManager` type.
pub trait ReadonlySessionManager {
    fn get_session_id(&self) -> &str;
    fn get_cwd(&self) -> &str;
    fn get_session_dir(&self) -> &Path;
    fn get_session_file(&self) -> Option<&Path>;
    fn get_session_name(&self) -> Option<String>;
    fn get_leaf_id(&self) -> Option<&str>;
    fn get_leaf_entry(&self) -> Option<&SessionEntry>;
    fn get_entry(&self, id: &str) -> Option<&SessionEntry>;
    fn get_children(&self, parent_id: &str) -> Vec<&SessionEntry>;
    fn get_label(&self, entry_id: &str) -> Option<&str>;
    fn get_branch(&self, from_id: Option<&str>) -> Vec<SessionEntry>;
    fn get_header(&self) -> Option<&SessionHeader>;
    fn get_entries(&self) -> Vec<&SessionEntry>;
    fn get_tree(&self) -> Vec<SessionTreeNode>;
    fn build_context(&self) -> SessionContext;
    fn build_session_projection(&self) -> SessionProjection;
    fn build_context_entries(&self) -> Vec<SessionEntry>;
    fn is_persisted(&self) -> bool;
    fn uses_default_session_dir(&self) -> bool;
}

/// 会话文件的独占写锁（`flock`，跨进程有效，进程退出/句柄关闭自动释放）。
pub struct SessionWriteLock {
    file: fs::File,
    path: PathBuf,
}

impl SessionWriteLock {
    /// 为会话文件取独占锁。`<session>.lock` 文件本身不存数据，只作为锁载体。
    fn acquire(session_file: &Path) -> Result<Self, String> {
        let path = session_lock_path(session_file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create session dir for lock: {e}"))?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("Failed to open session lock {}: {e}", path.display()))?;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|_| {
            format!(
                "Session {} is already open for writing by another process (lock {})",
                session_file.display(),
                path.display()
            )
        })?;
        Ok(Self { file, path })
    }

    /// 锁文件路径（诊断信息用）。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionWriteLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

impl std::fmt::Debug for SessionWriteLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWriteLock")
            .field("path", &self.path)
            .finish()
    }
}

/// 会话锁文件路径：`<session file>.lock`。
fn session_lock_path(session_file: &Path) -> PathBuf {
    let mut os = session_file.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

pub struct SessionManager {
    session_id: String,
    session_file: Option<PathBuf>,
    session_dir: PathBuf,
    cwd: String,
    persist: bool,
    flushed: bool,
    file_entries: Vec<FileEntry>,
    /// Entry id -> index in `file_entries`. Entries stay owned by
    /// `file_entries`; this map only stores indices so the session history is
    /// never duplicated in memory.
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    label_timestamps_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    last_run_prompt: Option<String>,
    /// 单写者独占锁（`open_exclusive` 时持有；随 manager 释放）。
    write_lock: Option<Arc<SessionWriteLock>>,
    /// Cached edit-aware projected context, keyed by
    /// `(file_entries.len(), leaf_id)` and cleared on wholesale replacement.
    projection_cache: std::sync::Mutex<
        Option<(
            (usize, Option<String>),
            Vec<pi_agent_core::types::AgentMessage>,
        )>,
    >,
}

impl SessionManager {
    /// Default session directory for a cwd, mirroring TS
    /// `getDefaultSessionDir(cwd, agentDir)`:
    /// `{agent_dir}/sessions/--encoded-cwd--`.
    ///
    /// The cwd segment is essential — without it every project's sessions
    /// would share one flat directory, and `SessionManager::list` (which
    /// resolves the same encoded path) would never find them.
    pub fn default_session_dir(cwd: &str, agent_dir: &str) -> String {
        config::get_default_session_dir(cwd, Some(agent_dir))
            .to_string_lossy()
            .to_string()
    }

    pub fn new(
        cwd: &str,
        session_dir: &str,
        session_file: Option<&str>,
        persist: bool,
        new_session_options: Option<NewSessionOptions>,
    ) -> Self {
        let resolved_cwd = config::resolve_path(cwd);
        let resolved_session_dir = PathBuf::from(session_dir);

        if persist && !resolved_session_dir.exists() {
            fs::create_dir_all(&resolved_session_dir).ok();
        }

        let mut mgr = Self {
            session_id: String::new(),
            session_file: None,
            session_dir: resolved_session_dir,
            cwd: resolved_cwd,
            persist,
            flushed: false,
            file_entries: Vec::new(),
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            label_timestamps_by_id: HashMap::new(),
            leaf_id: None,
            last_run_prompt: None,
            write_lock: None,
            projection_cache: std::sync::Mutex::new(None),
        };

        if let Some(sf) = session_file {
            mgr.set_session_file(sf);
        } else {
            mgr.new_session(new_session_options);
        }

        mgr
    }

    /// Open an existing session file, matching TS SessionManager.open().
    /// Extracts cwd from the session header if no cwd_override is provided.
    /// Derives session_dir from the file's parent directory if not provided.
    pub fn open(path: &str, session_dir: Option<&str>, cwd_override: Option<&str>) -> Self {
        let resolved_path = std::path::PathBuf::from(config::resolve_path(path));
        // Read the file once and reuse the parsed entries (match TS #6793:
        // avoid reading and parsing the session twice when opened).
        let entries = load_entries_from_file(&resolved_path);
        let header_cwd = entries.iter().find_map(|e| match e {
            FileEntry::Header(h) => Some(h.cwd.clone()),
            _ => None,
        });
        let cwd = cwd_override
            .map(|s| s.to_string())
            .or(header_cwd)
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        let dir = match session_dir {
            Some(d) => std::path::PathBuf::from(d),
            None => resolved_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
        };
        let mut mgr = Self::new(&cwd, &dir.to_string_lossy(), None, true, None);
        mgr.session_file = Some(resolved_path.clone());
        if resolved_path.exists() {
            mgr.set_session_file_with_entries(&resolved_path, entries);
        } else {
            mgr.new_session(None);
            mgr.session_file = Some(resolved_path);
        }
        mgr
    }

    /// 以单写者语义打开会话文件：先拿独占锁（`flock`，进程退出自动释放），
    /// 拿不到就报错——同一个会话同时只能有一个写入者（worker-per-session 的
    /// 前提）。读历史/给 UI 看用 [`Self::open_read_only`]，它不抢锁。
    pub fn open_exclusive(
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Result<Self, String> {
        let resolved = PathBuf::from(config::resolve_path(path));
        let lock = SessionWriteLock::acquire(&resolved)?;
        let mut mgr = Self::open(path, session_dir, cwd_override);
        mgr.write_lock = Some(Arc::new(lock));
        Ok(mgr)
    }

    /// 只读打开：能读历史、能跑只读查询，但永不落盘，也不抢写锁
    /// （可与写者共存）。
    pub fn open_read_only(
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Self {
        let mut mgr = Self::open(path, session_dir, cwd_override);
        mgr.persist = false;
        mgr
    }

    /// 本 manager 是否会把变更写回会话文件（`open_read_only` 为 `false`）。
    pub fn is_writable(&self) -> bool {
        self.persist
    }

    /// In-memory clone used to preview boundary drafts without committing them
    /// (TS `_createBoundaryPreviewManager`). The clone never persists.
    pub fn preview_clone(&self) -> SessionManager {
        SessionManager {
            session_id: self.session_id.clone(),
            session_file: None,
            session_dir: self.session_dir.clone(),
            cwd: self.cwd.clone(),
            persist: false,
            flushed: true,
            file_entries: self.file_entries.clone(),
            by_id: self.by_id.clone(),
            labels_by_id: self.labels_by_id.clone(),
            label_timestamps_by_id: self.label_timestamps_by_id.clone(),
            leaf_id: self.leaf_id.clone(),
            last_run_prompt: self.last_run_prompt.clone(),
            write_lock: None,
            projection_cache: std::sync::Mutex::new(None),
        }
    }

    pub fn set_session_file(&mut self, session_file: &str) {
        let resolved = PathBuf::from(config::resolve_path(session_file));
        self.session_file = Some(resolved.clone());

        if resolved.exists() {
            let entries = load_entries_from_file(&resolved);
            self.set_session_file_with_entries(&resolved, entries);
        } else {
            let explicit_path = self.session_file.clone();
            self.new_session(None);
            self.session_file = explicit_path; // preserve explicit path from --session flag
        }
    }

    /// Apply already-parsed session entries to this manager without re-reading
    /// the file (match TS #6793: avoid reading and parsing the session twice).
    fn set_session_file_with_entries(&mut self, resolved: &Path, entries: Vec<FileEntry>) {
        self.file_entries = entries;
        *self
            .projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        // If file was empty, initialize with a valid session header.
        // If non-empty but did not parse as a pi session, fail without modifying it.
        if self.file_entries.is_empty() {
            if resolved.metadata().map(|m| m.len()).unwrap_or(0) > 0 {
                panic!(
                    "Session file is not a valid pi session: {}",
                    resolved.display()
                );
            }
            self.new_session(None);
            self.session_file = Some(resolved.to_path_buf());
            // Rewrite file with the new header
            if self.persist {
                if let Ok(mut f) = fs::File::create(resolved) {
                    if let Some(FileEntry::Header(h)) = self.file_entries.first() {
                        let _ = writeln!(f, "{}", serde_json::to_string(&h).unwrap_or_default());
                    }
                }
            }
            self.flushed = true;
            return;
        }

        // Extract session ID from header
        let header = self.file_entries.iter().find_map(|e| match e {
            FileEntry::Header(h) => Some(h),
            _ => None,
        });
        self.session_id = header
            .map(|h| h.id.clone())
            .unwrap_or_else(create_session_id);

        // Run migration if needed
        if migrate_entries_to_current(&mut self.file_entries) {
            // Rewrite file with migrated entries
            if self.persist {
                if let Ok(mut f) = fs::File::create(resolved) {
                    for fe in &self.file_entries {
                        let line = match fe {
                            FileEntry::Header(h) => serde_json::to_string(&h).unwrap_or_default(),
                            FileEntry::Entry(e) => serde_json::to_string(&e).unwrap_or_default(),
                            FileEntry::RawJson(v) => serde_json::to_string(&v).unwrap_or_default(),
                        };
                        let _ = writeln!(f, "{}", line);
                    }
                }
            }
        }

        self.rebuild_index();
        self.flushed = true;
    }

    fn new_session(&mut self, options: Option<NewSessionOptions>) {
        *self
            .projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Some(ref opt_id) = options.as_ref().and_then(|o| o.id.clone()) {
            assert_valid_session_id(opt_id);
        }

        self.session_id = options
            .as_ref()
            .and_then(|o| o.id.clone())
            .unwrap_or_else(create_session_id);
        self.leaf_id = None;
        self.file_entries.clear();
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.flushed = false;

        let timestamp = Utc::now().to_rfc3339();

        let header = SessionHeader {
            entry_type: "session".to_string(),
            version: Some(CURRENT_SESSION_VERSION),
            id: self.session_id.clone(),
            timestamp: timestamp.clone(),
            cwd: self.cwd.clone(),
            parent_session: options.and_then(|o| o.parent_session),
        };

        self.file_entries.push(FileEntry::Header(header));

        if self.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let session_file = self
                .session_dir
                .join(format!("{}_{}.jsonl", file_timestamp, self.session_id));
            if let Some(parent) = session_file.parent() {
                fs::create_dir_all(parent).ok();
            }
            self.session_file = Some(session_file);
        }
    }

    /// Rebuild the id index and label cache from the persisted entry order.
    ///
    /// Matches TS `_buildIndex`: the leaf is the last session entry in file
    /// order. Do not infer it from the tree (e.g. "last entry without
    /// children"), because a branched session can have multiple leaves and
    /// HashMap iteration order would pick an arbitrary one.
    fn rebuild_index(&mut self) {
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;

        for (index, entry) in self.file_entries.iter().enumerate() {
            if let FileEntry::Entry(e) = entry {
                self.by_id.insert(e.id().to_string(), index);
                self.leaf_id = Some(e.id().to_string());

                if let SessionEntry::Label {
                    target_id,
                    label,
                    timestamp,
                    ..
                } = e
                {
                    if let Some(l) = label {
                        self.labels_by_id.insert(target_id.clone(), l.clone());
                        self.label_timestamps_by_id
                            .insert(target_id.clone(), timestamp.clone());
                    } else {
                        self.labels_by_id.remove(target_id);
                        self.label_timestamps_by_id.remove(target_id);
                    }
                }
            }
        }
    }

    fn has_assistant(&self) -> bool {
        self.file_entries.iter().any(|fe| match fe {
            FileEntry::Entry(SessionEntry::Message { message, .. }) => {
                message.get("role").and_then(|r| r.as_str()) == Some("assistant")
            }
            _ => false,
        })
    }

    fn persist_entry_str(&mut self, json: &str) {
        if !self.persist || self.session_file.is_none() {
            return;
        }

        let Some(session_file) = self.session_file.as_ref() else {
            return;
        };
        let has_assistant = self.has_assistant();
        if !has_assistant {
            // Before first assistant message: just track state, don't write yet
            if self.flushed {
                // File was already fully written, append incrementally
                if let Ok(mut f) = fs::OpenOptions::new().append(true).open(session_file) {
                    let _ = writeln!(f, "{}", json);
                }
            }
            // If not flushed, stay in not-flushed state so full rewrite happens when assistant arrives
            return;
        }

        if !self.flushed {
            // First assistant message: rewrite entire file atomically.
            // 覆盖写（truncate）：文件可能已存在——ACP 模式预创建空会话文件
            // 并已写入 header（"wx" 会因文件存在而失败，导致消息永不落盘）。
            // file_entries 是完整状态（含从文件加载的旧条目），覆盖写安全。
            if let Ok(mut f) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(session_file)
            {
                for fe in &self.file_entries {
                    let line = match fe {
                        FileEntry::Header(h) => serde_json::to_string(&h).unwrap_or_default(),
                        FileEntry::Entry(e) => serde_json::to_string(&e).unwrap_or_default(),
                        FileEntry::RawJson(v) => serde_json::to_string(&v).unwrap_or_default(),
                    };
                    let _ = writeln!(f, "{}", line);
                }
            }
            self.flushed = true;
        } else {
            // File is in sync, append incrementally
            if let Ok(mut f) = fs::OpenOptions::new().append(true).open(session_file) {
                let _ = writeln!(f, "{}", json);
            }
        }
    }

    #[allow(dead_code)]
    fn append_entry(&mut self, entry: SessionEntry) {
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let id = entry.id().to_string();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
    }

    pub fn append_message(&mut self, message: serde_json::Value) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::Message {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            message,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    /// Append a usage entry on the current branch (TS `appendUsage`).
    ///
    /// Usage entries carry no model context; they record what a request cost,
    /// such as a `cache_warm` refresh, so footer totals and notices can report
    /// it.
    pub fn append_usage(
        &mut self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: pi_agent_core::pi_ai_types::Usage,
        note: Option<&str>,
    ) -> SessionEntry {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::Usage {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            kind: kind.to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            usage,
            note: note.map(std::string::ToString::to_string),
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry.clone()));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id);
        self.persist_entry_str(&json);
        entry
    }

    pub fn append_thinking_level_change(&mut self, thinking_level: &str) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::ThinkingLevelChange {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            thinking_level: thinking_level.to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::ModelChange {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            provider: provider.to_string(),
            model_id: model_id.to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_compaction(
        &mut self,
        summary: &str,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<serde_json::Value>,
        from_hook: Option<bool>,
        usage: Option<serde_json::Value>,
    ) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        // Preserve the complete prompt/tool state at the compaction boundary
        // (TS `getCurrentSystemMessage(buildSessionProjection().messages)`).
        let system_message = pi_ai::utils::transcript::get_current_system_message(
            &self.build_session_projection().messages,
        )
        .map(|mut message| {
            let timestamp_ms = DateTime::parse_from_rfc3339(&timestamp)
                .map(|dt| dt.timestamp_millis())
                .unwrap_or_else(|_| Utc::now().timestamp_millis());
            if let Some(object) = message.as_object_mut() {
                object.insert("timestamp".to_string(), serde_json::json!(timestamp_ms));
            }
            message
        });
        // `null` creates a self-retaining compaction that keeps no preceding
        // entries (TS `firstKeptEntryId ?? id`).
        let first_kept = first_kept_entry_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| id.clone());
        let entry = SessionEntry::Compaction {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            summary: summary.to_string(),
            first_kept_entry_id: first_kept,
            tokens_before,
            details,
            usage,
            from_hook,
            system_message,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_context_edit(
        &mut self,
        target_id: &str,
        replacement: serde_json::Value,
    ) -> Result<String, String> {
        let valid = replacement.is_null()
            || (replacement.is_object()
                && replacement
                    .get("content")
                    .is_some_and(|c| c.is_string() || c.is_array()));
        if !valid {
            return Err(
                "Context edit replacement must be null or contain string/array content".into(),
            );
        }
        let Some(target) = self.get_entry(target_id) else {
            return Err(format!("Entry {target_id} not found"));
        };
        if !self.get_branch(None).iter().any(|e| e.id() == target_id) {
            return Err(format!("Entry {target_id} is not on the active branch"));
        }
        let editable = match target {
            SessionEntry::CustomMessage { .. } => true,
            SessionEntry::Message { message, .. } => matches!(
                message.get("role").and_then(|r| r.as_str()),
                Some("user") | Some("assistant") | Some("toolResult")
            ),
            _ => false,
        };
        if !editable {
            return Err(format!(
                "Entry {target_id} does not contribute editable model content"
            ));
        }
        let target_role = match target {
            SessionEntry::Message { message, .. } => message
                .get("role")
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string(),
            _ => "custom".to_string(),
        };
        // assistant/toolResult content is an array; normalize a string
        // replacement into a text block (TS `appendContextEdit`).
        let normalized = if !replacement.is_null()
            && (target_role == "assistant" || target_role == "toolResult")
            && replacement.get("content").is_some_and(|c| c.is_string())
        {
            let text = replacement
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or_default()
                .to_string();
            serde_json::json!({ "content": [{ "type": "text", "text": text }] })
        } else {
            replacement
        };

        let id = generate_id(&self.by_id);
        let entry = SessionEntry::ContextEdit {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp: Utc::now().to_rfc3339(),
            target_id: target_id.to_string(),
            replacement: normalized,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        Ok(id)
    }

    /// 追加一条 context reset 条目：它之前的条目不再进入模型上下文，
    /// `note`（交接说明）作为新上下文的第一条用户消息。
    ///
    /// 返回新条目 id。
    pub fn append_context_reset(&mut self, note: Option<&str>) -> String {
        let id = generate_id(&self.by_id);
        let entry = SessionEntry::ContextReset {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp: Utc::now().to_rfc3339(),
            note: note.map(str::to_string),
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_branch_summary(
        &mut self,
        from_id: &str,
        summary: &str,
        details: Option<serde_json::Value>,
        from_hook: Option<bool>,
        usage: Option<serde_json::Value>,
    ) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::BranchSummary {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            from_id: from_id.to_string(),
            summary: summary.to_string(),
            details,
            usage,
            from_hook,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_custom_entry(
        &mut self,
        custom_type: &str,
        data: Option<serde_json::Value>,
    ) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::Custom {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            custom_type: custom_type.to_string(),
            data,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_session_info(&mut self, name: &str) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        // Sanitize: replace \r\n with spaces, then trim (matching TS behavior)
        let sanitized: String = name
            .chars()
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        let sanitized = sanitized.trim().to_string();
        let name = if sanitized.is_empty() {
            None
        } else {
            Some(sanitized)
        };
        let entry = SessionEntry::SessionInfo {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            name,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn append_custom_message_entry(
        &mut self,
        custom_type: &str,
        content: serde_json::Value,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> String {
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::CustomMessage {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            custom_type: custom_type.to_string(),
            content,
            display,
            details,
        };
        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn get_leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn get_leaf_entry(&self) -> Option<&SessionEntry> {
        self.leaf_id.as_deref().and_then(|id| self.get_entry(id))
    }

    pub fn get_entry(&self, id: &str) -> Option<&SessionEntry> {
        lookup_entry(&self.file_entries, &self.by_id, id)
    }

    pub fn get_children(&self, parent_id: &str) -> Vec<&SessionEntry> {
        self.by_id
            .values()
            .filter_map(|index| self.file_entries.get(*index))
            .filter_map(FileEntry::as_entry)
            .filter(|e| e.parent_id() == Some(parent_id))
            .collect()
    }

    pub fn get_label(&self, entry_id: &str) -> Option<&str> {
        self.labels_by_id.get(entry_id).map(|s| s.as_str())
    }

    pub fn get_branch(&self, from_id: Option<&str>) -> Vec<SessionEntry> {
        let start_id = from_id.or(self.leaf_id.as_deref());
        let start = match start_id.and_then(|id| self.get_entry(id)) {
            Some(e) => e,
            None => return Vec::new(),
        };

        let mut path = Vec::new();
        let mut current = Some(start);
        while let Some(entry) = current {
            path.push(entry.clone());
            current = entry.parent_id().and_then(|pid| self.get_entry(pid));
        }
        path.reverse();
        path
    }

    pub fn get_header(&self) -> Option<&SessionHeader> {
        self.file_entries.first().and_then(|e| match e {
            FileEntry::Header(h) => Some(h),
            _ => None,
        })
    }

    pub fn get_entries(&self) -> Vec<&SessionEntry> {
        self.file_entries
            .iter()
            .filter_map(|e| match e {
                FileEntry::Entry(entry) => Some(entry),
                _ => None,
            })
            .collect()
    }
}

impl ReadonlySessionManager for SessionManager {
    fn get_session_id(&self) -> &str {
        self.get_session_id()
    }
    fn get_cwd(&self) -> &str {
        self.get_cwd()
    }
    fn get_session_dir(&self) -> &Path {
        self.get_session_dir()
    }
    fn get_session_file(&self) -> Option<&Path> {
        self.get_session_file()
    }
    fn get_session_name(&self) -> Option<String> {
        self.get_session_name()
    }
    fn get_leaf_id(&self) -> Option<&str> {
        self.get_leaf_id()
    }
    fn get_leaf_entry(&self) -> Option<&SessionEntry> {
        self.get_leaf_entry()
    }
    fn get_entry(&self, id: &str) -> Option<&SessionEntry> {
        self.get_entry(id)
    }
    fn get_children(&self, parent_id: &str) -> Vec<&SessionEntry> {
        self.get_children(parent_id)
    }
    fn get_label(&self, entry_id: &str) -> Option<&str> {
        self.get_label(entry_id)
    }
    fn get_branch(&self, from_id: Option<&str>) -> Vec<SessionEntry> {
        self.get_branch(from_id)
    }
    fn get_header(&self) -> Option<&SessionHeader> {
        self.get_header()
    }
    fn get_entries(&self) -> Vec<&SessionEntry> {
        self.get_entries()
    }
    fn get_tree(&self) -> Vec<SessionTreeNode> {
        self.get_tree()
    }
    fn build_context(&self) -> SessionContext {
        self.build_context()
    }
    fn build_session_projection(&self) -> SessionProjection {
        self.build_session_projection()
    }
    fn build_context_entries(&self) -> Vec<SessionEntry> {
        self.build_context_entries()
    }
    fn is_persisted(&self) -> bool {
        self.is_persisted()
    }
    fn uses_default_session_dir(&self) -> bool {
        self.uses_default_session_dir()
    }
}

impl SessionManager {
    pub fn get_session_id(&self) -> &str {
        &self.session_id
    }

    pub fn get_cwd(&self) -> &str {
        &self.cwd
    }

    pub fn get_session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn get_session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    /// Returns whether this session manager persists to disk.
    pub fn is_persisted(&self) -> bool {
        self.persist
    }

    /// Returns whether this session uses the default session directory for its cwd.
    pub fn uses_default_session_dir(&self) -> bool {
        let default = config::get_default_session_dir(&self.cwd, None);
        self.session_dir == default
    }

    /// Build the active, compaction-aware entry list for context/rendering.
    /// Uses tree traversal from current leaf.
    pub fn build_context_entries(&self) -> Vec<SessionEntry> {
        build_context_entries_from_file(&self.file_entries, &self.by_id, self.leaf_id.as_deref())
    }

    pub fn get_session_name(&self) -> Option<String> {
        let entries = self.get_entries();
        for entry in entries.iter().rev() {
            if let SessionEntry::SessionInfo { name, .. } = entry {
                if let Some(n) = name {
                    let trimmed = n.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
                return None;
            }
        }
        None
    }

    pub fn build_context(&self) -> SessionContext {
        build_session_context_from_file(&self.file_entries, &self.by_id, self.leaf_id.as_deref())
    }

    pub fn build_session_projection(&self) -> SessionProjection {
        build_session_projection_from_file(&self.file_entries, &self.by_id, self.leaf_id.as_deref())
    }

    /// Finalized, edit-aware typed model context (TS projection `.messages`).
    pub fn build_projected_context_messages(&self) -> Vec<pi_agent_core::types::AgentMessage> {
        let key = (self.file_entries.len(), self.leaf_id.clone());
        if let Ok(cache) = self.projection_cache.lock() {
            if let Some((cached_key, messages)) = cache.as_ref() {
                if *cached_key == key {
                    return messages.clone();
                }
            }
        }
        let messages = crate::core::compaction::build_projected_context_messages(
            &self.file_entries,
            &self.by_id,
            self.leaf_id.as_deref(),
        );
        if let Ok(mut cache) = self.projection_cache.lock() {
            *cache = Some((key, messages.clone()));
        }
        messages
    }

    pub fn navigate_to(&mut self, entry_id: &str) -> bool {
        if self.by_id.contains_key(entry_id) {
            self.leaf_id = Some(entry_id.to_string());
            true
        } else {
            false
        }
    }

    pub fn navigate_to_parent(&mut self) -> bool {
        if let Some(leaf_id) = &self.leaf_id {
            if let Some(entry) = self.get_entry(leaf_id) {
                if let Some(parent_id) = entry.parent_id() {
                    self.leaf_id = Some(parent_id.to_string());
                    return true;
                }
            }
        }
        false
    }

    /// Create a branch from the current leaf, returning the new leaf ID.
    /// The branch is created by appending a BranchSummary entry that marks
    /// the fork point, then resetting the leaf to the specified entry.
    /// Returns the entry ID that was branched from.
    pub fn branch(&mut self, from_id: Option<&str>) -> Option<String> {
        let target_id = from_id
            .map(|id| id.to_string())
            .or_else(|| self.leaf_id.clone())?;

        if !self.by_id.contains_key(&target_id) {
            panic!("Entry {} not found", target_id);
        }

        // Reset leaf to the target entry, effectively creating a branch
        self.leaf_id = Some(target_id.clone());
        Some(target_id)
    }

    /// Reset the leaf pointer to null (before any entries), matching TS
    /// `resetLeaf()`. The next append creates a new root entry.
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
    }

    /// Start a new branch with a summary of the abandoned path (TS
    /// `branchWithSummary`).
    ///
    /// `branch_from_id == None` resets to the root. The summary entry's
    /// `parentId` is the destination branch point and `fromId` is the leaf
    /// that was active before the branch. Returns the summary entry id.
    pub fn branch_with_summary(
        &mut self,
        branch_from_id: Option<&str>,
        summary: &str,
        details: Option<serde_json::Value>,
        from_hook: Option<bool>,
        usage: Option<serde_json::Value>,
    ) -> Result<String, String> {
        if let Some(branch_from_id) = branch_from_id {
            if !self.by_id.contains_key(branch_from_id) {
                return Err(format!("Entry {branch_from_id} not found"));
            }
        }

        let from_id = self.leaf_id.clone().unwrap_or_else(|| "root".to_string());
        self.leaf_id = branch_from_id.map(str::to_string);
        let summary_id = self.append_branch_summary(&from_id, summary, details, from_hook, usage);
        Ok(summary_id)
    }

    /// Create a new branched session file from the current session.
    /// Copies all entries up to (and including) the specified entry_id into
    /// a new session file. Returns the path to the new session file.
    /// Handles labels: filters out LabelEntry from path, re-chains parentIds,
    /// and writes label entries at the end (matching TS behavior).
    pub fn create_branched_session(
        &mut self,
        entry_id: &str,
        target_cwd: Option<&str>,
    ) -> Result<String, String> {
        if !self.by_id.contains_key(entry_id) {
            return Err(format!("Entry not found: {}", entry_id));
        }

        let cwd = target_cwd.unwrap_or(self.cwd.as_str());
        let timestamp = Utc::now().to_rfc3339();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_id = create_session_id();
        let new_file = self
            .session_dir
            .join(format!("{}_{}.jsonl", file_timestamp, new_id));

        // Build the path from root to the specified entry
        let mut path: Vec<&SessionEntry> = Vec::new();
        let mut current = self.get_entry(entry_id);
        while let Some(entry) = current {
            path.push(entry);
            current = entry.parent_id().and_then(|pid| self.get_entry(pid));
        }
        path.reverse();

        // Filter out LabelEntry from path and re-chain parentIds
        // (matching TS behavior: labels are real tree entries, removing them
        // requires re-chaining to avoid orphaned subtrees)
        let mut path_without_labels: Vec<SessionEntry> = Vec::new();
        let mut path_parent_id: Option<String> = None;
        for entry in &path {
            if matches!(entry, SessionEntry::Label { .. }) {
                continue;
            }
            let mut cloned = (*entry).clone();
            // Re-chain parentId
            match &mut cloned {
                SessionEntry::Message {
                    ref mut parent_id, ..
                }
                | SessionEntry::Usage {
                    ref mut parent_id, ..
                }
                | SessionEntry::ThinkingLevelChange {
                    ref mut parent_id, ..
                }
                | SessionEntry::ModelChange {
                    ref mut parent_id, ..
                }
                | SessionEntry::Compaction {
                    ref mut parent_id, ..
                }
                | SessionEntry::BranchSummary {
                    ref mut parent_id, ..
                }
                | SessionEntry::Custom {
                    ref mut parent_id, ..
                }
                | SessionEntry::CustomMessage {
                    ref mut parent_id, ..
                }
                | SessionEntry::ContextEdit {
                    ref mut parent_id, ..
                }
                | SessionEntry::ContextReset {
                    ref mut parent_id, ..
                }
                | SessionEntry::SessionInfo {
                    ref mut parent_id, ..
                } => {
                    *parent_id = path_parent_id.clone();
                }
                SessionEntry::Label { .. } => unreachable!(),
            }
            path_parent_id = Some(cloned.id().to_string());
            path_without_labels.push(cloned);
        }

        // Collect labels for entries in the path
        let path_entry_ids: std::collections::HashSet<String> = path_without_labels
            .iter()
            .map(|e| e.id().to_string())
            .collect();
        let mut labels_to_write: Vec<(String, String, String)> = Vec::new();
        for (target_id, label) in &self.labels_by_id {
            if path_entry_ids.contains(target_id) {
                if let Some(ts) = self.label_timestamps_by_id.get(target_id) {
                    labels_to_write.push((target_id.clone(), label.clone(), ts.clone()));
                }
            }
        }

        let new_header = SessionHeader {
            entry_type: "session".to_string(),
            version: Some(CURRENT_SESSION_VERSION),
            id: new_id.clone(),
            timestamp: timestamp.clone(),
            cwd: cwd.to_string(),
            parent_session: self
                .session_file
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
        };

        // Build label entries
        let last_entry_id = path_without_labels.last().map(|e| e.id().to_string());
        let mut label_parent_id = last_entry_id;
        let mut label_entries: Vec<SessionEntry> = Vec::new();
        let mut used_ids: std::collections::HashSet<String> = path_entry_ids.clone();
        for (target_id, label, label_ts) in &labels_to_write {
            let label_id = loop {
                let candidate = create_session_id();
                if !used_ids.contains(&candidate) {
                    used_ids.insert(candidate.clone());
                    break candidate;
                }
            };
            let label_entry = SessionEntry::Label {
                id: label_id,
                parent_id: label_parent_id,
                timestamp: label_ts.clone(),
                target_id: target_id.clone(),
                label: Some(label.clone()),
            };
            label_parent_id = Some(label_entry.id().to_string());
            label_entries.push(label_entry);
        }

        // Update in-memory state (matching TS behavior)
        let mut new_file_entries: Vec<FileEntry> = Vec::new();
        new_file_entries.push(FileEntry::Header(new_header));
        for entry in &path_without_labels {
            new_file_entries.push(FileEntry::Entry(entry.clone()));
        }
        for entry in &label_entries {
            new_file_entries.push(FileEntry::Entry(entry.clone()));
        }
        self.file_entries = new_file_entries;
        *self
            .projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.session_id = new_id;
        self.session_file = Some(new_file.clone());
        self.rebuild_index();

        // Only write the file now if it contains an assistant message.
        // Otherwise defer to persist_entry_str(), matching the new_session() contract
        // and avoiding the duplicate-header bug.
        let has_assistant = self.has_assistant();
        if has_assistant {
            // Write the new session file
            if let Some(parent) = new_file.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&new_file)
                .map_err(|e| e.to_string())?;
            writeln!(
                f,
                "{}",
                serde_json::to_string(
                    &self
                        .file_entries
                        .first()
                        .map(|fe| match fe {
                            FileEntry::Header(h) => serde_json::to_value(h).unwrap_or_default(),
                            _ => serde_json::Value::Null,
                        })
                        .unwrap_or(serde_json::Value::Null)
                )
                .unwrap_or_default()
            )
            .map_err(|e| e.to_string())?;
            for fe in &self.file_entries[1..] {
                if let FileEntry::Entry(e) = fe {
                    writeln!(f, "{}", serde_json::to_string(&e).unwrap_or_default())
                        .map_err(|e| e.to_string())?;
                }
            }
            self.flushed = true;
        } else {
            self.flushed = false;
        }

        Ok(new_file.to_string_lossy().to_string())
    }

    pub fn get_tree(&self) -> Vec<SessionTreeNode> {
        let entries = self.get_entries();
        let mut node_map: HashMap<String, SessionTreeNode> = HashMap::new();
        let mut roots: Vec<SessionTreeNode> = Vec::new();

        // Create nodes with resolved labels
        for entry in &entries {
            let label = self.labels_by_id.get(entry.id()).cloned();
            let label_timestamp = self.label_timestamps_by_id.get(entry.id()).cloned();
            node_map.insert(
                entry.id().to_string(),
                SessionTreeNode {
                    entry: (*entry).clone(),
                    children: Vec::new(),
                    label,
                    label_timestamp,
                },
            );
        }

        // Build tree: first pass to collect parent-child relationships
        // We need to avoid simultaneous mutable borrows, so we collect children separately
        let mut child_parent: Vec<(String, String)> = Vec::new(); // (child_id, parent_id)
        for entry in &entries {
            let entry_id = entry.id().to_string();
            let parent_id = entry.parent_id().map(|s| s.to_string());

            let is_root = match &parent_id {
                None => true,
                Some(pid) if pid == &entry_id => true,
                _ => false,
            };

            if is_root {
                if let Some(node) = node_map.remove(&entry_id) {
                    roots.push(node);
                }
            } else if let Some(pid) = &parent_id {
                if node_map.contains_key(pid) {
                    child_parent.push((entry_id, pid.clone()));
                } else {
                    // Orphan - treat as root
                    if let Some(node) = node_map.remove(&entry_id) {
                        roots.push(node);
                    }
                }
            }
        }

        // Second pass: assign children to parents
        for (child_id, parent_id) in child_parent {
            if let Some(child_node) = node_map.remove(&child_id) {
                if let Some(parent_node) = node_map.get_mut(&parent_id) {
                    parent_node.children.push(child_node);
                } else {
                    // Parent was already removed (shouldn't happen, but handle gracefully)
                    roots.push(child_node);
                }
            }
        }

        // Any remaining nodes in node_map are orphans
        for (_, node) in node_map.drain() {
            roots.push(node);
        }

        // Sort children by timestamp (oldest first) using iterative approach
        let mut stack: Vec<&mut SessionTreeNode> = roots.iter_mut().collect();
        while let Some(node) = stack.pop() {
            node.children
                .sort_by(|a, b| a.entry.timestamp().cmp(b.entry.timestamp()));
            stack.extend(node.children.iter_mut());
        }

        roots
    }

    pub fn set_label(&mut self, target_id: &str, label: Option<&str>) -> String {
        if !self.by_id.contains_key(target_id) {
            panic!("Entry {} not found", target_id);
        }
        let id = generate_id(&self.by_id);
        let timestamp = Utc::now().to_rfc3339();
        let entry = SessionEntry::Label {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp: timestamp.clone(),
            target_id: target_id.to_string(),
            label: label.map(|l| l.to_string()),
        };

        if let Some(l) = label {
            self.labels_by_id
                .insert(target_id.to_string(), l.to_string());
            self.label_timestamps_by_id
                .insert(target_id.to_string(), timestamp);
        } else {
            self.labels_by_id.remove(target_id);
            self.label_timestamps_by_id.remove(target_id);
        }

        let json = serde_json::to_string(&entry).unwrap_or_default();
        let index = self.file_entries.len();
        self.file_entries.push(FileEntry::Entry(entry));
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.persist_entry_str(&json);
        id
    }

    pub fn fork_from(
        source_path: &str,
        target_cwd: &str,
        session_dir: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Result<Self, String> {
        let resolved_source = PathBuf::from(config::resolve_path(source_path));
        let resolved_target_cwd = config::resolve_path(target_cwd);

        let source_entries = load_entries_from_file(&resolved_source);
        if source_entries.is_empty() {
            return Err(format!(
                "Cannot fork: source session file is empty or invalid: {}",
                resolved_source.display()
            ));
        }

        let source_header = source_entries.iter().find_map(|e| match e {
            FileEntry::Header(h) => Some(h.clone()),
            _ => None,
        });

        let _source_header = match source_header {
            Some(h) => h,
            None => {
                return Err(format!(
                    "Cannot fork: source session has no header: {}",
                    resolved_source.display()
                ))
            }
        };

        let dir = match session_dir {
            Some(d) => PathBuf::from(d),
            None => config::get_default_session_dir(&resolved_target_cwd, None),
        };

        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        }

        if let Some(ref opts) = options {
            if let Some(ref id) = opts.id {
                assert_valid_session_id(id);
            }
        }

        let new_session_id = options
            .as_ref()
            .and_then(|o| o.id.clone())
            .unwrap_or_else(create_session_id);

        let timestamp = Utc::now().to_rfc3339();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = dir.join(format!("{}_{}.jsonl", file_timestamp, new_session_id));

        let new_header = SessionHeader {
            entry_type: "session".to_string(),
            version: Some(CURRENT_SESSION_VERSION),
            id: new_session_id.clone(),
            timestamp: timestamp.clone(),
            cwd: resolved_target_cwd.clone(),
            parent_session: Some(resolved_source.to_string_lossy().to_string()),
        };

        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&new_session_file)
                .map_err(|e| e.to_string())?;
            writeln!(
                f,
                "{}",
                serde_json::to_string(&new_header).unwrap_or_default()
            )
            .map_err(|e| e.to_string())?;

            for entry in &source_entries {
                if let FileEntry::Entry(e) = entry {
                    writeln!(f, "{}", serde_json::to_string(&e).unwrap_or_default())
                        .map_err(|e| e.to_string())?;
                }
            }
        }

        Ok(Self::new(
            &resolved_target_cwd,
            &dir.to_string_lossy(),
            Some(&new_session_file.to_string_lossy()),
            true,
            None,
        ))
    }

    pub async fn list(cwd: &str, session_dir: Option<&str>) -> Vec<SessionInfo> {
        let dir = match session_dir {
            Some(d) => PathBuf::from(d),
            None => config::get_default_session_dir(cwd, None),
        };
        let default_dir = config::get_default_session_dir(cwd, None);
        let filter_cwd = session_dir.is_some() && dir != default_dir;
        let resolved_cwd = config::resolve_path(cwd);

        let paths = tokio::task::spawn_blocking(move || {
            if dir.exists() {
                collect_session_jsonl_paths(&dir)
            } else {
                Vec::new()
            }
        })
        .await
        .unwrap_or_default();
        let mut sessions = list_session_infos_concurrent(paths, None, None).await;
        if filter_cwd {
            sessions.retain(|s| s.cwd == resolved_cwd);
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
        sessions
    }

    pub async fn list_all(session_dir: Option<&str>) -> Vec<SessionInfo> {
        let sessions_dir = match session_dir {
            Some(d) => PathBuf::from(d),
            None => config::get_sessions_dir(),
        };
        let custom = session_dir.is_some();

        // Discover candidate files off the async runtime, then parse session
        // info concurrently (matching TS `listAll`).
        let paths = tokio::task::spawn_blocking(move || {
            let mut paths = Vec::new();
            if !sessions_dir.exists() {
                return paths;
            }
            if custom {
                paths = collect_session_jsonl_paths(&sessions_dir);
            } else if let Ok(entries) = fs::read_dir(&sessions_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        paths.extend(collect_session_jsonl_paths(&path));
                    }
                }
            }
            paths
        })
        .await
        .unwrap_or_default();

        list_session_infos_concurrent(paths, None, None).await
    }

    /// Set the run prompt for this session. The run prompt is the user's
    /// active input text. It is preserved through tool/session refresh
    /// operations and can be retrieved via [take_run_prompt].
    pub fn set_run_prompt(&mut self, prompt: &str) {
        self.last_run_prompt = Some(prompt.to_string());
    }

    /// Mark the session as flushed, so the next persist rewrites the entire
    /// file from the in-memory tree rather than appending.
    pub fn set_flushed(&mut self) {
        self.flushed = true;
    }

    /// Take the run prompt, consuming it. Returns `None` if no run prompt
    /// was set or it was already taken. This is a one-shot get — the second
    /// call returns `None`.
    pub fn take_run_prompt(&mut self) -> Option<String> {
        self.last_run_prompt.take()
    }
}

#[allow(dead_code)]
impl FileEntry {
    fn id(&self) -> String {
        match self {
            FileEntry::Header(h) => h.id.clone(),
            FileEntry::Entry(e) => e.id().to_string(),
            FileEntry::RawJson(v) => v
                .get("id")
                .and_then(|id| id.as_str())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        }
    }
}

/// Progress callback for session list loading.
pub type SessionListProgressCallback = Arc<dyn Fn(usize, usize) + Send + Sync>;

/// List sessions from a directory with concurrent loading and progress reporting.
/// Uses a semaphore to limit concurrency (default 10).
pub async fn list_sessions_concurrent(
    dir: &Path,
    progress: Option<SessionListProgressCallback>,
    concurrency: Option<usize>,
) -> Vec<SessionInfo> {
    if !dir.exists() {
        return Vec::new();
    }
    let paths = collect_session_jsonl_paths(dir);
    list_session_infos_concurrent(paths, progress, concurrency).await
}

fn collect_session_jsonl_paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                paths.push(path);
            }
        }
    }
    paths
}

async fn list_session_infos_concurrent(
    paths: Vec<PathBuf>,
    progress: Option<SessionListProgressCallback>,
    concurrency: Option<usize>,
) -> Vec<SessionInfo> {
    let max_concurrency = concurrency.unwrap_or(10);
    if paths.is_empty() {
        return Vec::new();
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrency));
    let total = paths.len();
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();

    for path in paths {
        let sem = Arc::clone(&semaphore);
        let comp = Arc::clone(&completed);
        let prog = progress.clone();

        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire().await;
            let info = tokio::task::spawn_blocking(move || build_session_info(&path))
                .await
                .ok()
                .flatten();
            let done = comp.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if let Some(ref cb) = prog {
                cb(done, total);
            }
            info
        }));
    }

    let mut sessions: Vec<SessionInfo> = Vec::new();
    for handle in handles {
        if let Some(info) = handle.await.unwrap_or(None) {
            sessions.push(info);
        }
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
    sessions
}

/// Extract text content from a message's `content` field.
///
/// Matches the TS `extractTextContent()` behavior:
/// - If content is a string, return it directly.
/// - If content is an array of content blocks, join text from `type: "text"` blocks.
/// - Otherwise return None.
fn extract_text_content(message: &serde_json::Value) -> Option<String> {
    let content = message.get("content")?;
    if let Some(s) = content.as_str() {
        if s.is_empty() {
            return None;
        }
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        let texts: Vec<String> = arr
            .iter()
            .filter(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|block| {
                block
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
            })
            .collect();
        return if texts.is_empty() {
            None
        } else {
            Some(texts.join(" "))
        };
    }
    None
}

fn build_session_info(file_path: &Path) -> Option<SessionInfo> {
    let file = fs::File::open(file_path).ok()?;
    let mut reader = std::io::BufReader::new(file);

    let mut header: Option<SessionHeader> = None;
    let mut message_count = 0usize;
    let mut first_message = String::new();
    let mut all_messages: Vec<String> = Vec::new();
    let mut last_activity_time: Option<DateTime<Utc>> = None;
    let mut name: Option<String> = None;
    let mut line = String::new();

    // Stream line-by-line instead of materializing every entry: session
    // listings only need the header, message count, text preview and the
    // latest activity/name, and files can grow large.
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };

        if header.is_none() {
            if val.get("type").and_then(|v| v.as_str()) != Some("session") {
                return None;
            }
            let Ok(h) = serde_json::from_value::<SessionHeader>(val) else {
                return None;
            };
            if h.entry_type != "session" || h.id.is_empty() {
                return None;
            }
            header = Some(h);
            continue;
        }

        let Ok(entry) = serde_json::from_value::<SessionEntry>(val) else {
            continue;
        };
        match entry {
            SessionEntry::Message {
                message, timestamp, ..
            } => {
                message_count += 1;
                if let Ok(dt) = DateTime::parse_from_rfc3339(&timestamp) {
                    let dt = dt.to_utc();
                    last_activity_time = Some(
                        last_activity_time
                            .map(|t| if dt > t { dt } else { t })
                            .unwrap_or(dt),
                    );
                }
                // Match TS: only user and assistant messages contribute to allMessages
                let role = message.get("role").and_then(|r| r.as_str());
                let is_user_or_assistant = matches!(role, Some("user") | Some("assistant"));

                if let Some(text) = extract_text_content(&message) {
                    if is_user_or_assistant {
                        all_messages.push(text.clone());
                    }
                    if first_message.is_empty() && role == Some("user") {
                        first_message = text;
                    }
                }
            }
            SessionEntry::SessionInfo {
                name: n, timestamp, ..
            } => {
                if n.is_some() {
                    name = n;
                }
                if let Ok(dt) = DateTime::parse_from_rfc3339(&timestamp) {
                    let dt = dt.to_utc();
                    last_activity_time = Some(
                        last_activity_time
                            .map(|t| if dt > t { dt } else { t })
                            .unwrap_or(dt),
                    );
                }
            }
            _ => {}
        }
    }

    let header = header?;
    let created = DateTime::parse_from_rfc3339(&header.timestamp)
        .map(|dt| dt.to_utc())
        .ok()?;
    let modified = last_activity_time.unwrap_or(created);

    Some(SessionInfo {
        path: file_path.to_path_buf(),
        id: header.id,
        cwd: header.cwd,
        name,
        parent_session_path: header.parent_session,
        created,
        modified,
        message_count,
        first_message: if first_message.is_empty() {
            "(no messages)".to_string()
        } else {
            first_message
        },
        all_messages_text: all_messages.join(" "),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::fs;

    #[test]
    fn test_session_manager_new_session() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        assert!(!mgr.get_session_id().is_empty());
        assert_eq!(mgr.get_cwd(), "/tmp/test");
        assert!(mgr.get_leaf_id().is_none());
    }

    /// Regression: the default session dir must include the encoded cwd
    /// segment (TS `getDefaultSessionDirPath`). Without it, new sessions are
    /// written flat into `sessions/` while `SessionManager::list` looks in
    /// `sessions/--cwd--/`, so `--continue`/`--resume` and the resume hint
    /// can never find them.
    #[test]
    fn test_default_session_dir_encodes_cwd() {
        let agent = tempfile::tempdir().unwrap();
        let agent_str = agent.path().to_str().unwrap();
        let dir = SessionManager::default_session_dir("/home/me/project", agent_str);
        assert!(
            dir.ends_with("sessions/--home-me-project--"),
            "default session dir must be cwd-scoped, got: {dir}"
        );
    }

    #[test]
    fn test_append_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let msg = serde_json::json!({
            "role": "user",
            "content": "Hello"
        });
        let id = mgr.append_message(msg);
        assert!(!id.is_empty());
        assert_eq!(mgr.get_leaf_id(), Some(id.as_str()));
    }

    #[test]
    fn test_append_thinking_level_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let id = mgr.append_thinking_level_change("high");
        assert!(!id.is_empty());
    }

    #[test]
    fn test_append_model_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let id = mgr.append_model_change("anthropic", "claude-3-opus");
        assert!(!id.is_empty());
    }

    #[test]
    fn test_build_context() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        mgr.append_thinking_level_change("medium");
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Hi there"
        }));

        let ctx = mgr.build_context();
        assert_eq!(ctx.thinking_level, "medium");
        assert_eq!(ctx.messages.len(), 2);
    }

    /// Usage entries chain onto the branch, stay out of model context, and
    /// round-trip through the session file (TS `appendUsage`).
    #[test]
    fn test_append_usage_stays_out_of_context() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = crate::core::session_manager::SessionManager::new(
            "/tmp/test",
            dir.path().to_str().unwrap(),
            None,
            false,
            None,
        );
        let user_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0
        }));
        let usage = pi_agent_core::pi_ai_types::Usage {
            input: 1000,
            cache_read: 900,
            ..Default::default()
        };
        let entry = mgr.append_usage(
            "cache_warm",
            "anthropic",
            "claude-sonnet-5",
            usage,
            Some("extension override"),
        );

        assert_eq!(entry.parent_id(), Some(user_id.as_str()));
        assert!(matches!(
            &entry,
            SessionEntry::Usage { kind, note: Some(note), .. }
                if kind == "cache_warm" && note == "extension override"
        ));
        assert!(
            mgr.get_branch(None)
                .iter()
                .any(|e| matches!(e, SessionEntry::Usage { .. })),
            "usage entry is on the branch"
        );
        assert_eq!(
            mgr.build_projected_context_messages().len(),
            1,
            "a usage entry adds no model context"
        );
    }

    #[test]
    fn test_navigate_to() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let id1 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "First"
        }));
        let id2 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Second"
        }));

        assert!(mgr.navigate_to(&id1));
        assert_eq!(mgr.get_leaf_id(), Some(id1.as_str()));

        assert!(mgr.navigate_to(&id2));
        assert_eq!(mgr.get_leaf_id(), Some(id2.as_str()));
    }

    #[test]
    fn test_get_branch() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let id1 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "First"
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Second"
        }));

        let branch = mgr.get_branch(Some(&id1));
        assert_eq!(branch.len(), 1);
    }

    #[test]
    fn test_session_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        assert!(mgr.get_session_name().is_none());

        mgr.append_session_info("My Session");
        assert_eq!(mgr.get_session_name(), Some("My Session".to_string()));
    }

    #[test]
    fn test_persist_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().to_str().unwrap();

        let mut mgr = SessionManager::new("/tmp/test", session_dir, None, true, None);

        // User message alone doesn't trigger file write (matches TS behavior:
        // entries are buffered until first assistant message)
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));

        // Assistant message triggers full file write
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Hi there!"
        }));

        let session_file = mgr.get_session_file().unwrap().to_path_buf();
        assert!(session_file.exists());

        let content = fs::read_to_string(&session_file).unwrap();
        assert!(content.contains("\"type\":\"session\""));
        assert!(content.contains("\"type\":\"message\""));
    }

    #[test]
    fn test_session_entries_use_ts_camel_case_wire_format() {
        let value = serde_json::json!({
            "type": "compaction",
            "id": "c1",
            "parentId": "p1",
            "timestamp": "2026-01-01T00:00:00Z",
            "summary": "summary",
            "firstKeptEntryId": "k1",
            "tokensBefore": 42,
            "fromHook": true,
            "systemMessage": {"role": "system", "content": "prompt", "timestamp": 1}
        });
        let entry: SessionEntry = serde_json::from_value(value).unwrap();
        match &entry {
            SessionEntry::Compaction {
                parent_id,
                first_kept_entry_id,
                tokens_before,
                from_hook,
                system_message,
                ..
            } => {
                assert_eq!(parent_id.as_deref(), Some("p1"));
                assert_eq!(first_kept_entry_id, "k1");
                assert_eq!(*tokens_before, 42);
                assert_eq!(*from_hook, Some(true));
                assert_eq!(system_message.as_ref().unwrap()["content"], "prompt");
            }
            other => panic!("expected compaction, got {other:?}"),
        }

        let serialized = serde_json::to_value(&entry).unwrap();
        assert_eq!(serialized["parentId"], "p1");
        assert_eq!(serialized["firstKeptEntryId"], "k1");
        assert_eq!(serialized["tokensBefore"], 42);
        assert!(serialized.get("parent_id").is_none());
        assert!(serialized.get("systemMessage").is_some());
    }

    #[test]
    fn test_load_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().to_str().unwrap();

        let mut mgr = SessionManager::new("/tmp/test", session_dir, None, true, None);

        // User message alone doesn't trigger file write (matches TS behavior)
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));

        // Assistant message triggers full file write
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Hi there!"
        }));

        let session_file = mgr.get_session_file().unwrap().to_path_buf();
        let session_id = mgr.get_session_id().to_string();

        let mgr2 = SessionManager::new(
            "/tmp/test",
            session_dir,
            Some(session_file.to_str().unwrap()),
            true,
            None,
        );

        assert_eq!(mgr2.get_session_id(), session_id);
        assert_eq!(mgr2.get_entries().len(), 2);
    }
    #[test]
    fn test_append_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));

        let id = mgr.append_compaction("Summary text", Some(&msg_id), 1000, None, None, None);
        assert!(!id.is_empty());
    }

    fn new_test_manager(dir: &tempfile::TempDir) -> SessionManager {
        SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None)
    }

    /// context reset 是模型上下文边界：之前的对话出上下文，交接说明作为
    /// 新上下文的第一条用户消息；之后再追加的消息照常接在后面。
    #[test]
    fn test_context_reset_drops_prior_context_and_projects_handoff_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "old question"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "old answer"}]
        }));
        assert_eq!(mgr.build_context().messages.len(), 2);

        let first_reset = mgr.append_context_reset(Some("continue with task B"));
        let ctx = mgr.build_context();
        assert_eq!(ctx.messages.len(), 1, "only the handoff note survives");
        assert_eq!(ctx.messages[0]["role"], "user");
        assert_eq!(
            ctx.messages[0]["content"],
            serde_json::json!("[Context Handoff]\ncontinue with task B")
        );

        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "new question"
        }));
        let ctx = mgr.build_context();
        assert_eq!(
            ctx.messages
                .iter()
                .map(|m| m["content"].clone())
                .collect::<Vec<_>>(),
            vec![
                serde_json::json!("[Context Handoff]\ncontinue with task B"),
                serde_json::json!("new question"),
            ]
        );

        // 第二次 reset（无交接说明）把上一次的交接说明也一起丢出上下文。
        let second_reset = mgr.append_context_reset(None);
        assert_ne!(first_reset, second_reset);
        let ctx = mgr.build_context();
        assert!(ctx.messages.is_empty(), "got {:?}", ctx.messages);
    }

    /// reset 与压缩取最新的边界：压缩之后再 reset，旧摘要也不再进上下文。
    #[test]
    fn test_context_reset_after_compaction_discards_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        mgr.append_message(serde_json::json!({"role": "user", "content": "a"}));
        let kept = mgr.append_message(serde_json::json!({"role": "user", "content": "b"}));
        mgr.append_compaction("summary of a and b", Some(&kept), 100, None, None, None);
        let compacted = mgr.build_context();
        assert!(
            compacted.messages.iter().any(|m| m["content"]
                .as_str()
                .is_some_and(|c| c.contains("summary of a and b"))),
            "compaction summary is in context: {:?}",
            compacted.messages
        );

        mgr.append_context_reset(Some("handoff"));
        let ctx = mgr.build_context();
        assert_eq!(ctx.messages.len(), 1);
        assert_eq!(
            ctx.messages[0]["content"],
            serde_json::json!("[Context Handoff]\nhandoff")
        );
    }

    /// 条目写盘后重读：投影里只有新上下文（重新打开会话不会把旧历史拉回来）。
    #[test]
    fn test_context_reset_survives_session_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let session_file = dir.path().join("reset.jsonl");
        let mut mgr = SessionManager::new(
            "/tmp/test",
            dir.path().to_str().unwrap(),
            Some(&session_file.to_string_lossy()),
            true,
            None,
        );
        mgr.append_message(serde_json::json!({"role": "user", "content": "old"}));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "old answer"}]
        }));
        mgr.append_context_reset(Some("handoff"));
        mgr.append_message(serde_json::json!({"role": "user", "content": "new"}));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "new answer"}]
        }));
        let path = mgr.get_session_file().expect("persisted session file");

        let reopened = SessionManager::open(&path.to_string_lossy(), None, None);
        let messages = reopened.build_session_projection().messages;
        let contents: Vec<serde_json::Value> =
            messages.iter().map(|m| m["content"].clone()).collect();
        assert_eq!(
            contents,
            vec![
                serde_json::json!("[Context Handoff]\nhandoff"),
                serde_json::json!("new"),
                serde_json::json!([{"type": "text", "text": "new answer"}]),
            ],
            "reopening resumes from the reset boundary, not the dropped history"
        );
    }

    #[test]
    fn test_context_edit_null_omits_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        let msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "secret"
        }));
        assert_eq!(mgr.build_context().messages.len(), 1);

        mgr.append_context_edit(&msg_id, serde_json::Value::Null)
            .unwrap();
        let ctx = mgr.build_context();
        assert!(
            ctx.messages.is_empty(),
            "omitted target contributes no messages: {:?}",
            ctx.messages
        );
    }

    #[test]
    fn test_context_edit_normalizes_string_for_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        let msg_id = mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "hi"}],
            "api": "a", "provider": "p", "model": "m",
            "usage": {},
            "stopReason": "stop",
            "timestamp": 0
        }));
        mgr.append_context_edit(
            &msg_id,
            serde_json::json!({ "content": "replacement text" }),
        )
        .unwrap();
        let ctx = mgr.build_context();
        assert_eq!(ctx.messages.len(), 1);
        let content = ctx.messages[0].get("content").unwrap();
        assert!(
            content.is_array(),
            "assistant content stays an array: {content:?}"
        );
        assert_eq!(content[0]["text"], "replacement text");
    }

    #[test]
    fn test_build_projected_context_messages_applies_edits() {
        use pi_agent_core::types::AgentMessage;
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        let user_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "secret"}],
            "timestamp": 0
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "keep"}],
            "timestamp": 0
        }));
        // No edit yet: both messages are present.
        assert_eq!(mgr.build_projected_context_messages().len(), 2);

        mgr.append_context_edit(&user_id, serde_json::Value::Null)
            .unwrap();
        let messages = mgr.build_projected_context_messages();
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            AgentMessage::User { content, .. } => {
                assert_eq!(content.len(), 1);
            }
            other => panic!("expected remaining user message, got {other:?}"),
        }
    }

    #[test]
    fn test_context_edit_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        let msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "x"
        }));
        // Unknown target.
        assert!(mgr
            .append_context_edit("missing", serde_json::Value::Null)
            .is_err());
        // Invalid replacement shape.
        assert!(mgr
            .append_context_edit(&msg_id, serde_json::json!(42))
            .is_err());
        assert!(mgr
            .append_context_edit(&msg_id, serde_json::json!({ "other": 1 }))
            .is_err());
        // Non-editable target (thinking-level change / label).
        let tl_id = mgr.append_thinking_level_change("high");
        assert!(mgr
            .append_context_edit(&tl_id, serde_json::Value::Null)
            .is_err());
    }

    #[test]
    fn test_append_compaction_null_is_self_retaining() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "one"
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "two"
        }));
        mgr.append_compaction("summary text", None, 10, None, None, None);
        let ctx = mgr.build_context();
        assert_eq!(
            ctx.messages.len(),
            1,
            "keeps no preceding entries: {:?}",
            ctx.messages
        );
        assert!(ctx.messages[0]
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap()
            .contains("summary text"));
    }

    #[test]
    fn test_append_compaction_captures_system_message() {
        use pi_agent_core::types::AgentMessage;

        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        mgr.append_message(serde_json::json!({
            "role": "system",
            "content": [{"type": "text", "text": "system prompt"}],
            "timestamp": 123
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "hello"
        }));
        let compaction_id = mgr.append_compaction("summary", None, 10, None, None, None);

        let entry = mgr.get_entry(&compaction_id).unwrap();
        let SessionEntry::Compaction { system_message, .. } = entry else {
            panic!("expected compaction entry");
        };
        let system_message = system_message
            .as_ref()
            .expect("compaction must preserve the current system message");
        assert_eq!(system_message["role"], "system");
        assert_eq!(system_message["content"], "system prompt");
        assert!(system_message["timestamp"].is_i64());

        let serialized = serde_json::to_value(entry).unwrap();
        assert!(
            serialized.get("systemMessage").is_some(),
            "must serialize as camelCase systemMessage: {serialized}"
        );

        // The boundary system message is replayed before the summary.
        let context = mgr.build_context();
        assert_eq!(context.messages[0]["role"], "system");
        assert_eq!(context.messages[0]["content"], "system prompt");
        assert_eq!(context.messages[1]["role"], "user");

        let typed = mgr.build_projected_context_messages();
        assert!(
            matches!(typed.first(), Some(AgentMessage::System { .. })),
            "typed projection must start with the boundary system message: {typed:?}"
        );
        assert!(matches!(
            typed.get(1),
            Some(AgentMessage::CompactionSummary { .. })
        ));
    }

    #[test]
    fn test_compaction_drops_system_messages_from_retained_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = new_test_manager(&dir);
        let sys_id = mgr.append_message(serde_json::json!({
            "role": "system",
            "content": "old system",
            "timestamp": 1
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "kept user",
            "timestamp": 2
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "kept assistant",
            "timestamp": 3
        }));
        mgr.append_compaction("summary", Some(&sys_id), 10, None, None, None);
        mgr.append_message(serde_json::json!({
            "role": "system",
            "content": "after compaction",
            "timestamp": 4
        }));

        let context_entries = mgr.build_context_entries();
        let roles: Vec<Option<&str>> = context_entries
            .iter()
            .map(|entry| match entry {
                SessionEntry::Message { message, .. } => {
                    message.get("role").and_then(|role| role.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            roles,
            vec![None, Some("user"), Some("assistant"), Some("system")],
            "retained system messages are dropped, later ones stay: {context_entries:?}"
        );
    }

    #[test]
    fn test_open_restores_leaf_to_last_file_entry_on_branched_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, true, None);
        let id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "root"}));
        mgr.append_message(serde_json::json!({"role": "assistant", "content": "reply"}));
        mgr.branch(Some(&id1));
        let branch_id =
            mgr.append_message(serde_json::json!({"role": "user", "content": "branch"}));
        let file = mgr.get_session_file().unwrap().to_path_buf();

        let reopened = SessionManager::open(file.to_str().unwrap(), None, None);
        assert_eq!(reopened.get_leaf_id(), Some(branch_id.as_str()));
        assert_eq!(
            reopened.get_leaf_entry().map(SessionEntry::id),
            Some(branch_id.as_str())
        );
    }

    #[test]
    fn test_build_context_single_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let _old_msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Old message 1"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Old response 1"
        }));
        let kept_msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Kept message"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Kept response"
        }));
        mgr.append_compaction(
            "Summary of old messages",
            Some(&kept_msg_id),
            1000,
            None,
            None,
            None,
        );
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "New message"
        }));

        let ctx = mgr.build_context();
        // Should have: compaction summary + kept messages + new messages
        assert!(ctx.messages.len() >= 3);
        // First message should contain the compaction summary text
        let first_content = ctx.messages[0]
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(first_content.contains("Summary of old messages"));
    }

    #[test]
    fn test_build_context_multiple_compactions() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let _msg1 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "First"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Response 1"
        }));
        let msg2 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Second"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Response 2"
        }));
        // First compaction
        mgr.append_compaction("First summary", Some(&msg2), 1000, None, None, None);
        let msg3 = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Third"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Response 3"
        }));
        // Second compaction
        mgr.append_compaction("Second summary", Some(&msg3), 2000, None, None, None);
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Fourth"
        }));

        let ctx = mgr.build_context();
        // Should have: second summary + kept messages + new messages
        assert!(ctx.messages.len() >= 2);
        // The first message should contain the most recent compaction summary
        let first_content = ctx.messages[0]
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(first_content.contains("Second summary"));
    }

    #[test]
    fn test_build_context_no_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "Hi there"
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "How are you?"
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": "I am fine"
        }));

        let ctx = mgr.build_context();
        // Without compaction, all messages should be present
        assert_eq!(ctx.messages.len(), 4);
    }
    #[test]
    fn test_custom_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let id = mgr.append_custom_entry("my_extension", Some(serde_json::json!({"key": "value"})));
        assert!(!id.is_empty());
    }

    #[test]
    fn test_label() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        let msg_id = mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Hello"
        }));

        mgr.set_label(&msg_id, Some("important"));
        assert_eq!(mgr.get_label(&msg_id), Some("important"));

        mgr.set_label(&msg_id, None);
        assert_eq!(mgr.get_label(&msg_id), None);
    }

    #[test]
    fn test_get_tree() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Root"
        }));
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": "Child"
        }));

        let tree = mgr.get_tree();
        assert!(!tree.is_empty());
    }

    #[test]
    fn test_run_prompt_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        mgr.set_run_prompt("write a test");
        let prompt = mgr.take_run_prompt();
        assert_eq!(prompt, Some("write a test".to_string()));

        // Second take should return None
        assert!(mgr.take_run_prompt().is_none());
    }

    #[test]
    fn test_run_prompt_not_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        assert!(mgr.take_run_prompt().is_none());
    }

    #[test]
    fn test_run_prompt_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);

        mgr.set_run_prompt("first prompt");
        mgr.set_run_prompt("second prompt");
        let prompt = mgr.take_run_prompt();
        assert_eq!(prompt, Some("second prompt".to_string()));
    }

    #[test]
    fn test_derive_short_session_id() {
        let id = derive_short_session_id();
        assert!(!id.is_empty());
        assert!(id.len() <= 12); // short enough
    }

    // ============================================================
    // Branch operations
    // ============================================================

    #[test]
    fn test_branch_creates_branch_at_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "hello"}));
        let _id2 = mgr.append_message(serde_json::json!({"role": "assistant", "content": "hi"}));

        // Branch from the first message
        let branch_point = mgr.branch(Some(&id1));
        assert_eq!(branch_point, Some(id1.clone()));
        assert_eq!(mgr.get_leaf_id(), Some(id1.as_str()));
    }

    #[test]
    fn test_branch_from_nonexistent_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mgr.branch(Some("nonexistent"));
        }));
        assert!(result.is_err());
    }

    #[test]
    fn test_branch_without_from_id_uses_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let _id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "hello"}));
        let id2 = mgr.append_message(serde_json::json!({"role": "assistant", "content": "hi"}));

        // Branch from current leaf (id2)
        let branch_point = mgr.branch(None);
        assert_eq!(branch_point, Some(id2.clone()));
        assert_eq!(mgr.get_leaf_id(), Some(id2.as_str()));
    }

    #[test]
    fn test_reset_leaf_clears_leaf_and_next_append_is_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let _id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "first"}));
        let _id2 =
            mgr.append_message(serde_json::json!({"role": "assistant", "content": "second"}));

        mgr.reset_leaf();
        assert_eq!(mgr.get_leaf_id(), None);

        let id3 = mgr.append_message(serde_json::json!({"role": "user", "content": "root again"}));
        assert_eq!(mgr.get_entry(&id3).and_then(SessionEntry::parent_id), None);
    }

    #[test]
    fn test_branch_with_summary_uses_destination_parent_and_source_from_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "hello"}));
        let id2 = mgr.append_message(serde_json::json!({"role": "assistant", "content": "world"}));

        let summary_id = mgr
            .branch_with_summary(Some(&id1), "Test summary", None, None, None)
            .unwrap();

        // _appendEntry advances the leaf to the new summary entry.
        assert_eq!(mgr.get_leaf_id(), Some(summary_id.as_str()));

        let summary_entry = mgr.get_entry(&summary_id).unwrap();
        if let SessionEntry::BranchSummary {
            parent_id,
            from_id,
            summary,
            ..
        } = summary_entry
        {
            assert_eq!(parent_id.as_deref(), Some(id1.as_str()));
            assert_eq!(from_id, &id2);
            assert_eq!(summary, "Test summary");
        } else {
            panic!("Expected BranchSummary entry");
        }
    }

    #[test]
    fn test_branch_with_summary_null_destination_starts_new_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "hello"}));

        let summary_id = mgr
            .branch_with_summary(None, "Summary", None, None, None)
            .unwrap();
        let summary_entry = mgr.get_entry(&summary_id).unwrap();
        if let SessionEntry::BranchSummary {
            parent_id, from_id, ..
        } = summary_entry
        {
            assert_eq!(parent_id, &None);
            assert_eq!(from_id, &id1);
        } else {
            panic!("Expected BranchSummary entry");
        }
    }

    #[test]
    fn test_branch_with_summary_invalid_destination_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let result = mgr.branch_with_summary(Some("nonexistent"), "summary", None, None, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_create_branched_session_creates_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, true, None);
        let _id1 = mgr.append_message(serde_json::json!({"role": "user", "content": "hello"}));
        let _id2 = mgr.append_message(serde_json::json!({"role": "assistant", "content": "world"}));

        let result = mgr.create_branched_session(&_id2, None);
        assert!(result.is_ok());

        let new_path = result.unwrap();
        assert!(std::path::Path::new(&new_path).exists());

        // Clean up
        std::fs::remove_file(&new_path).ok();
    }

    #[test]
    fn test_create_branched_session_invalid_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr =
            SessionManager::new("/tmp/test", dir.path().to_str().unwrap(), None, false, None);
        let result = mgr.create_branched_session("nonexistent", None);
        assert!(result.is_err());
    }

    // ============================================================
    // Version migration
    // ============================================================

    #[test]
    fn test_is_valid_session_file_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.jsonl");
        let header = SessionHeader {
            entry_type: "session".to_string(),
            version: Some(3),
            id: "test-id".to_string(),
            timestamp: Utc::now().to_rfc3339(),
            cwd: "/tmp".to_string(),
            parent_session: None,
        };
        let json = serde_json::to_string(&header).unwrap();
        std::fs::write(&file_path, &json).unwrap();
        assert!(is_valid_session_file(&file_path));
    }

    #[test]
    fn test_is_valid_session_file_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("invalid.jsonl");
        std::fs::write(&file_path, "not json content").unwrap();
        assert!(!is_valid_session_file(&file_path));
    }

    #[test]
    fn test_is_valid_session_file_nonexistent() {
        assert!(!is_valid_session_file(Path::new("/nonexistent/file.jsonl")));
    }

    #[test]
    fn test_migrate_v1_to_v2_adds_ids() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("v1_session.jsonl");

        // Create a v1 session file (no version field, minimal entries)
        let v1_header = serde_json::json!({
            "type": "session",
            "id": "v1-session",
            "timestamp": "2024-01-01T00:00:00Z",
            "cwd": "/tmp"
        });
        let v1_message = serde_json::json!({
            "type": "message",
            "message": {"role": "user", "content": "hello"}
        });

        let mut f = fs::File::create(&file_path).unwrap();
        writeln!(f, "{}", serde_json::to_string(&v1_header).unwrap()).unwrap();
        writeln!(f, "{}", serde_json::to_string(&v1_message).unwrap()).unwrap();
        drop(f);

        let result = migrate_session_file(&file_path);
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 2);

        // Header should now have version = 3
        if let FileEntry::Header(h) = &entries[0] {
            assert_eq!(h.version, Some(3));
        } else {
            panic!("Expected header");
        }

        // Entry should have id (parent_id may be None for the first entry)
        if let FileEntry::Entry(e) = &entries[1] {
            assert!(!e.id().is_empty());
        } else {
            panic!("Expected entry");
        }

        // Clean up
        std::fs::remove_file(&file_path).ok();
    }

    #[test]
    fn test_migrate_v2_to_v3_adds_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("v2_session.jsonl");

        // Create a v2 session file
        let v2_header = serde_json::json!({
            "type": "session",
            "version": 2,
            "id": "v2-session",
            "timestamp": "2024-01-01T00:00:00Z",
            "cwd": "/tmp"
        });
        let v2_message = serde_json::json!({
            "type": "message",
            "id": "msg-1",
            "parent_id": null,
            "message": {"role": "user", "content": "hello"}
        });

        let mut f = fs::File::create(&file_path).unwrap();
        writeln!(f, "{}", serde_json::to_string(&v2_header).unwrap()).unwrap();
        writeln!(f, "{}", serde_json::to_string(&v2_message).unwrap()).unwrap();
        drop(f);

        let result = migrate_session_file(&file_path);
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 2);

        // Header should now have version = 3
        if let FileEntry::Header(h) = &entries[0] {
            assert_eq!(h.version, Some(3));
        } else {
            panic!("Expected header");
        }

        // Clean up
        std::fs::remove_file(&file_path).ok();
    }

    #[test]
    fn test_migrate_already_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("v3_session.jsonl");

        let v3_header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "v3-session",
            "timestamp": "2024-01-01T00:00:00Z",
            "cwd": "/tmp"
        });

        let mut f = fs::File::create(&file_path).unwrap();
        writeln!(f, "{}", serde_json::to_string(&v3_header).unwrap()).unwrap();
        drop(f);

        let result = migrate_session_file(&file_path);
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);

        // Version should still be 3
        if let FileEntry::Header(h) = &entries[0] {
            assert_eq!(h.version, Some(3));
        } else {
            panic!("Expected header");
        }

        // Clean up
        std::fs::remove_file(&file_path).ok();
    }

    #[tokio::test]
    async fn test_list_all_streams_session_info_and_skips_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.jsonl");
        let bad = dir.path().join("bad.jsonl");
        let mut f = fs::File::create(&good).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "session", "version": 3, "id": "s1",
                "timestamp": "2024-01-01T00:00:00Z", "cwd": "/tmp"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "message", "id": "m1", "parentId": null,
                "timestamp": "2024-01-01T00:00:01Z",
                "message": {"role": "user", "content": "hello"}
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "session_info", "id": "i1", "parentId": "m1",
                "timestamp": "2024-01-01T00:00:02Z", "name": "named"
            })
        )
        .unwrap();
        drop(f);
        // Not a session header: streaming parser must reject it.
        let mut b = fs::File::create(&bad).unwrap();
        writeln!(
            b,
            "{}",
            serde_json::json!({"type": "message", "id": "x", "timestamp": "2024-01-01T00:00:00Z"})
        )
        .unwrap();
        drop(b);

        let sessions = SessionManager::list_all(Some(dir.path().to_str().unwrap())).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "s1");
        assert_eq!(sessions[0].name.as_deref(), Some("named"));
        assert_eq!(sessions[0].message_count, 1);
        assert_eq!(sessions[0].first_message, "hello");
    }
}
