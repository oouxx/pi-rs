use pi_extensions::web_search::{WebFetchConfig, WebSearchConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::config;

// ============================================================================
// Settings types (matching TS interfaces)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    pub enabled: Option<bool>,
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
    /// Per-model token budgets keyed by `provider/modelId`
    /// (TS `compaction.modelOverrides`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_overrides:
        Option<std::collections::HashMap<String, crate::core::compaction::CompactionModelOverride>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummarySettings {
    pub reserve_tokens: Option<u64>,
    pub skip_prompt: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetrySettings {
    pub timeout_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_retry_delay_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RetrySettings {
    pub enabled: Option<bool>,
    pub max_retries: Option<u32>,
    pub base_delay_ms: Option<u64>,
    /// Cap for each agent-level retry delay in ms (TS `retry.maxAgentDelayMs`,
    /// default 60s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_delay_ms: Option<u64>,
    pub provider: Option<ProviderRetrySettings>,
}

impl RetrySettings {
    /// The effective delay cap (TS `DEFAULT_RETRY_POLICY.maxAgentDelayMs`).
    #[must_use]
    pub fn max_agent_delay_ms(&self) -> u64 {
        self.max_agent_delay_ms
            .unwrap_or(pi_ai::utils::retry::DEFAULT_MAX_AGENT_RETRY_DELAY_MS)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSettings {
    pub show_images: Option<bool>,
    pub image_width_cells: Option<u32>,
    pub clear_on_shrink: Option<bool>,
    pub show_terminal_progress: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImageSettings {
    pub auto_resize: Option<bool>,
    pub block_images: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgetsSettings {
    pub minimal: Option<u32>,
    pub low: Option<u32>,
    pub medium: Option<u32>,
    pub high: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownSettings {
    pub code_block_indent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WarningSettings {
    pub anthropic_extra_usage: Option<bool>,
}

/// Package source matching TS `PackageSource` type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PackageSource {
    String(String),
    Object {
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        autoload: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        extensions: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        skills: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompts: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        themes: Option<Vec<String>>,
    },
}

/// Default project trust matching TS `DefaultProjectTrust`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum DefaultProjectTrust {
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "always")]
    Always,
    #[serde(rename = "never")]
    Never,
}

/// Steering mode matching TS `"all" | "one-at-a-time"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SteeringMode {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "one-at-a-time")]
    OneAtATime,
}

#[allow(clippy::derivable_impls)]
impl Default for SteeringMode {
    fn default() -> Self {
        SteeringMode::OneAtATime
    }
}

/// Follow-up mode matching TS `"all" | "one-at-a-time"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum FollowUpMode {
    #[serde(rename = "all")]
    All,
    #[default]
    #[serde(rename = "one-at-a-time")]
    OneAtATime,
}

/// Double escape action matching TS `"fork" | "tree" | "none"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum DoubleEscapeAction {
    #[serde(rename = "fork")]
    Fork,
    #[default]
    #[serde(rename = "tree")]
    Tree,
    #[serde(rename = "none")]
    None,
}

/// Tree filter mode matching TS.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum TreeFilterMode {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "no-tools")]
    NoTools,
    #[serde(rename = "user-only")]
    UserOnly,
    #[serde(rename = "labeled-only")]
    LabeledOnly,
    #[serde(rename = "all")]
    All,
}

/// Output pad matching TS `0 | 1`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum OutputPad {
    #[serde(rename = "0")]
    Zero,
    #[default]
    #[serde(rename = "1")]
    One,
}

/// v0.87.1 stores `outputPad` as the number `0` or `1`; accept the string
/// form too for hand-written settings.
fn serialize_output_pad<S>(value: &Option<OutputPad>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(OutputPad::Zero) => serializer.serialize_u8(0),
        Some(OutputPad::One) => serializer.serialize_u8(1),
        None => serializer.serialize_none(),
    }
}

fn deserialize_output_pad<'de, D>(deserializer: D) -> Result<Option<OutputPad>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) if n.as_u64() == Some(0) => {
            Ok(Some(OutputPad::Zero))
        }
        Some(serde_json::Value::Number(n)) if n.as_u64() == Some(1) => {
            Ok(Some(OutputPad::One))
        }
        Some(serde_json::Value::String(s)) if s == "0" => Ok(Some(OutputPad::Zero)),
        Some(serde_json::Value::String(s)) if s == "1" => Ok(Some(OutputPad::One)),
        _ => Err(serde::de::Error::custom("outputPad must be 0 or 1")),
    }
}

/// Transport setting matching TS `TransportSetting`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum TransportSetting {
    #[serde(rename = "sse")]
    Sse,
    #[serde(rename = "websocket")]
    Websocket,
    #[serde(rename = "websocket-cached")]
    WebsocketCached,
    #[default]
    #[serde(rename = "auto")]
    Auto,
}

/// Prompt cache warming modes (TS `CACHE_WARMING_MODES`).
pub const CACHE_WARMING_MODES: [&str; 3] = ["off", "streaming", "idle"];

/// How long prompt caches are kept warm after a real request
/// (TS `CacheWarmingMode`). Global only, because each refresh costs money.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheWarmingMode {
    /// Never warm.
    Off,
    /// Warm only while the agent run that sent the request is active.
    #[default]
    Streaming,
    /// Keep warming while the session is idle, up to the idle horizon.
    Idle,
}

/// Main Settings struct matching TS `Settings` interface.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    // Core settings
    pub last_changelog_version: Option<String>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<String>,
    /// Per-model default thinking level overrides keyed by `provider/modelId`
    /// (TS `modelThinkingLevels`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_thinking_levels: Option<std::collections::HashMap<String, String>>,
    pub transport: Option<TransportSetting>,
    pub steering_mode: Option<SteeringMode>,
    pub follow_up_mode: Option<FollowUpMode>,
    pub theme: Option<String>,

    // Feature settings
    pub compaction: Option<CompactionSettings>,
    pub branch_summary: Option<BranchSummarySettings>,
    pub retry: Option<RetrySettings>,
    pub hide_thinking_block: Option<bool>,
    pub show_cache_miss_notices: Option<bool>,
    /// Prompt cache warming mode (TS `cacheWarming`, default "streaming").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_warming: Option<CacheWarmingMode>,

    // Editor / shell settings
    pub external_editor: Option<String>,
    pub shell_path: Option<String>,
    pub quiet_startup: Option<bool>,
    pub default_project_trust: Option<DefaultProjectTrust>,
    pub shell_command_prefix: Option<String>,
    pub npm_command: Option<Vec<String>>,

    // UI / display settings
    pub collapse_changelog: Option<bool>,
    pub enable_install_telemetry: Option<bool>,
    pub enable_analytics: Option<bool>,
    pub tracking_id: Option<String>,

    // Packages, extensions, skills, prompts, themes
    pub packages: Option<Vec<PackageSource>>,
    pub extensions: Option<Vec<String>>,
    /// Per-extension enable flags for the built-in extensions, keyed by stable
    /// id (`subagent`, `web_search`). **Opt-in**: missing ids are
    /// disabled, so a built-in must be explicitly set to `true` to load.
    /// Global/project objects merge per key so a project can override a single
    /// extension without dropping the rest.
    pub extensions_enabled: Option<HashMap<String, bool>>,
    /// `web_search` 工具的后端配置（pi-rs 扩展；TS 原版只有本地 Ollama）。
    /// 全局/项目两层按外层键浅合并，因此项目层可以只覆盖 `provider`，
    /// 或整段覆盖 `deepseek` / `searxng` / `ollama`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<WebSearchConfig>,
    /// `web_fetch` 工具的后端配置，与 `webSearch` 独立（pi-rs 扩展）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_fetch: Option<WebFetchConfig>,
    pub skills: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
    pub enable_skill_commands: Option<bool>,

    // Terminal / image settings
    pub terminal: Option<TerminalSettings>,
    pub images: Option<ImageSettings>,

    // Model / thinking settings
    pub enabled_models: Option<Vec<String>>,
    pub thinking_budgets: Option<ThinkingBudgetsSettings>,

    // Initial built-in tool selection (TS 0.84.2 `defaultTools`).
    pub default_tools: Option<Vec<String>>,

    // Editor / display settings
    pub double_escape_action: Option<DoubleEscapeAction>,
    pub tree_filter_mode: Option<TreeFilterMode>,
    pub editor_padding_x: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_output_pad",
        deserialize_with = "deserialize_output_pad"
    )]
    pub output_pad: Option<OutputPad>,
    pub autocomplete_max_visible: Option<u32>,
    pub show_hardware_cursor: Option<bool>,
    /// TS `fullscreenCopyOnSelect` (default true): copy the app-owned
    /// fullscreen text selection to the clipboard on mouse release.
    pub fullscreen_copy_on_select: Option<bool>,

    // Markdown / warnings
    pub markdown: Option<MarkdownSettings>,
    pub warnings: Option<WarningSettings>,

    // Session / network settings
    pub session_dir: Option<String>,
    pub http_proxy: Option<String>,
    pub http_idle_timeout_ms: Option<u64>,
    pub websocket_connect_timeout_ms: Option<u64>,

    // Catch-all for unknown fields
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

// ============================================================================
// defaultTools resolution (matching TS DEFAULT_TOOL_NAMES / resolveDefaultTools)
// ============================================================================

/// Tools enabled at startup when `defaultTools` does not change them
/// (TS `DEFAULT_TOOL_NAMES`).
pub const DEFAULT_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

/// `+name` / `-name` entries add to / remove from the inherited selection.
fn is_tool_modifier(entry: &str) -> bool {
    entry.starts_with('+') || entry.starts_with('-')
}

/// Merge `defaultTools` of two settings layers (TS `mergeDefaultTools`): a list
/// containing only `+name`/`-name` entries is appended to the inherited
/// selection, anything else replaces it.
fn merge_default_tools(
    base: Option<&Vec<String>>,
    overrides: Option<&Vec<String>>,
) -> Option<Vec<String>> {
    let overrides = overrides?;
    match base {
        Some(base) if overrides.iter().all(|entry| is_tool_modifier(entry)) => {
            Some(base.iter().chain(overrides.iter()).cloned().collect())
        }
        _ => Some(overrides.clone()),
    }
}

/// Resolve a merged `defaultTools` list (TS `resolveDefaultTools`): plain names
/// replace `DEFAULT_TOOL_NAMES`, then `+name` adds and `-name` removes a tool in
/// list order. An empty list therefore disables every built-in tool.
fn resolve_default_tools(entries: &[String]) -> Vec<String> {
    let plain: Vec<String> = entries
        .iter()
        .filter(|entry| !is_tool_modifier(entry))
        .cloned()
        .collect();
    let mut tools: Vec<String> = if !plain.is_empty() || entries.is_empty() {
        plain
    } else {
        DEFAULT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect()
    };
    for entry in entries {
        if !is_tool_modifier(entry) {
            continue;
        }
        // The modifier is a single ASCII byte, so slicing is safe.
        let name = &entry[1..];
        let index = tools.iter().position(|tool| tool == name);
        if entry.starts_with('+') {
            if index.is_none() && !name.is_empty() {
                tools.push(name.to_string());
            }
        } else if let Some(index) = index {
            tools.remove(index);
        }
    }
    tools
}

// ============================================================================
// Deep merge (matching TS deepMergeSettings)
// ============================================================================

/// Deep merge settings: project/overrides take precedence, nested objects merge shallowly.
/// Matches TS `deepMergeSettings` behavior exactly.
#[allow(clippy::collapsible_if)]
fn deep_merge_settings(base: &Settings, overrides: &Settings) -> Settings {
    let base_json =
        serde_json::to_value(base).unwrap_or(serde_json::Value::Object(Default::default()));
    let overrides_json =
        serde_json::to_value(overrides).unwrap_or(serde_json::Value::Object(Default::default()));

    if let (serde_json::Value::Object(base_map), serde_json::Value::Object(overrides_map)) =
        (&base_json, &overrides_json)
    {
        let mut result = base_map.clone();
        for (key, value) in overrides_map {
            if value.is_null() {
                // TS: undefined values are skipped (null in JSON from Option::None)
                continue;
            }
            // For nested objects, merge shallowly (TS: { ...baseValue, ...overrideValue })
            if let Some(base_value) = base_map.get(key) {
                if value.is_object() && base_value.is_object() {
                    if let (
                        serde_json::Value::Object(base_obj),
                        serde_json::Value::Object(overlay_obj),
                    ) = (base_value, &value)
                    {
                        let mut merged_obj = base_obj.clone();
                        for (k, v) in overlay_obj {
                            if !v.is_null() {
                                merged_obj.insert(k.clone(), v.clone());
                            }
                        }
                        result.insert(key.clone(), serde_json::Value::Object(merged_obj));
                        continue;
                    }
                }
            }
            // For primitives and arrays, override wins
            result.insert(key.clone(), value.clone());
        }
        if let Ok(mut merged) =
            serde_json::from_value::<Settings>(serde_json::Value::Object(result))
        {
            // `defaultTools` merges specially (TS `mergeDefaultTools`): a
            // modifier-only overlay appends to the inherited list instead of
            // replacing it.
            if overrides.default_tools.is_some() {
                merged.default_tools = merge_default_tools(
                    base.default_tools.as_ref(),
                    overrides.default_tools.as_ref(),
                );
            }
            return merged;
        }
    }

    base.clone()
}

// ============================================================================
// Settings migration (matching TS migrateSettings)
// ============================================================================

/// Migrate old settings format to new format.
/// Matches TS `SettingsManager.migrateSettings()`.
fn migrate_settings(settings: &mut serde_json::Value) {
    if let serde_json::Value::Object(ref mut map) = settings {
        // Migrate queueMode -> steeringMode
        if let Some(queue_mode) = map.remove("queueMode") {
            if !map.contains_key("steeringMode") {
                map.insert("steeringMode".to_string(), queue_mode);
            }
        }

        // Migrate legacy websockets boolean -> transport enum
        if !map.contains_key("transport") {
            if let Some(websockets) = map.get("websockets").and_then(|v| v.as_bool()) {
                map.insert(
                    "transport".to_string(),
                    serde_json::Value::String(if websockets {
                        "websocket".to_string()
                    } else {
                        "sse".to_string()
                    }),
                );
            }
        }
        map.remove("websockets");

        // Migrate old skills object format to new array format
        let skills_clone = map.get("skills").cloned();
        if let Some(skills_val) = skills_clone {
            if let Some(skills_obj) = skills_val.as_object() {
                if let Some(enable_skill_commands) = skills_obj
                    .get("enableSkillCommands")
                    .and_then(|v| v.as_bool())
                {
                    if !map.contains_key("enableSkillCommands") {
                        map.insert(
                            "enableSkillCommands".to_string(),
                            serde_json::Value::Bool(enable_skill_commands),
                        );
                    }
                }
                if let Some(custom_dirs) = skills_obj
                    .get("customDirectories")
                    .and_then(|v| v.as_array())
                {
                    if !custom_dirs.is_empty() {
                        map.insert(
                            "skills".to_string(),
                            serde_json::Value::Array(custom_dirs.clone()),
                        );
                    } else {
                        map.remove("skills");
                    }
                } else {
                    map.remove("skills");
                }
            }
        }

        // Migrate retry.maxDelayMs -> retry.provider.maxRetryDelayMs
        if let Some(retry_val) = map.get_mut("retry") {
            if let Some(retry_obj) = retry_val.as_object_mut() {
                if let Some(max_delay_val) = retry_obj.remove("maxDelayMs") {
                    let max_delay_ms: u64 = serde_json::from_value(max_delay_val).unwrap_or(60000);
                    let provider = retry_obj
                        .entry("provider".to_string())
                        .or_insert(serde_json::Value::Object(serde_json::Map::new()));
                    if let Some(provider_obj) = provider.as_object_mut() {
                        if !provider_obj.contains_key("maxRetryDelayMs") {
                            provider_obj.insert(
                                "maxRetryDelayMs".to_string(),
                                serde_json::Value::Number(serde_json::Number::from(max_delay_ms)),
                            );
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// Settings storage trait and implementations
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsScope {
    Global,
    Project,
}

/// Lock-scoped settings mutation callback.
type SettingsLockFn = Box<dyn FnOnce(Option<&str>) -> Option<String> + Send>;

pub trait SettingsStorage: Send + Sync {
    fn with_lock(&self, scope: SettingsScope, f: SettingsLockFn);
}

pub struct FileSettingsStorage {
    global_settings_path: PathBuf,
    project_settings_path: PathBuf,
}

impl FileSettingsStorage {
    pub fn new(cwd: &str, agent_dir: &str) -> Self {
        let resolved_agent_dir = PathBuf::from(agent_dir);
        let resolved_cwd = PathBuf::from(cwd);
        Self {
            global_settings_path: resolved_agent_dir.join("settings.json"),
            project_settings_path: resolved_cwd
                .join(config::CONFIG_DIR_NAME)
                .join("settings.json"),
        }
    }

    fn path_for_scope(&self, scope: &SettingsScope) -> PathBuf {
        match scope {
            SettingsScope::Global => self.global_settings_path.clone(),
            SettingsScope::Project => self.project_settings_path.clone(),
        }
    }
}

impl SettingsStorage for FileSettingsStorage {
    fn with_lock(&self, scope: SettingsScope, f: SettingsLockFn) {
        let path = self.path_for_scope(&scope);
        let dir = path
            .parent()
            .unwrap_or_else(|| panic!("settings path has no parent: {}", path.display()));

        // Check if file exists before trying to read
        let current = if path.exists() {
            fs::read_to_string(&path).ok()
        } else {
            None
        };

        let next = f(current.as_deref());

        if let Some(new_content) = next {
            // Only create directory when we actually need to write
            if !dir.exists() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(&path, &new_content);
        }
    }
}

pub struct InMemorySettingsStorage {
    global: Mutex<Option<String>>,
    project: Mutex<Option<String>>,
}

impl InMemorySettingsStorage {
    pub fn new() -> Self {
        Self {
            global: Mutex::new(None),
            project: Mutex::new(None),
        }
    }
}

impl Default for InMemorySettingsStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsStorage for InMemorySettingsStorage {
    fn with_lock(&self, scope: SettingsScope, f: SettingsLockFn) {
        let mutex = match scope {
            SettingsScope::Global => &self.global,
            SettingsScope::Project => &self.project,
        };

        let mut guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_owned = guard.clone();
        let result = f(current_owned.as_deref());

        if let Some(new_content) = result {
            *guard = Some(new_content);
        }
    }
}

// ============================================================================
// SettingsError
// ============================================================================

#[derive(Debug, Clone)]
pub struct SettingsError {
    pub scope: SettingsScope,
    pub message: String,
}

// ============================================================================
// SettingsManager
// ============================================================================

#[allow(clippy::type_complexity)]
#[derive(Clone)]
pub struct SettingsManager {
    storage: Arc<dyn SettingsStorage>,
    global_settings: Settings,
    project_settings: Settings,
    settings: Settings,
    project_trusted: bool,
    /// Track global fields modified during session (matching TS modifiedFields)
    modified_fields: HashSet<String>,
    /// Track global nested field modifications (matching TS modifiedNestedFields)
    modified_nested_fields: HashMap<String, HashSet<String>>,
    /// Track project fields modified during session
    modified_project_fields: HashSet<String>,
    /// Track project nested field modifications
    modified_project_nested_fields: HashMap<String, HashSet<String>>,
    errors: Vec<SettingsError>,
}

impl SettingsManager {
    pub fn new(
        storage: Box<dyn SettingsStorage>,
        initial_global: Settings,
        initial_project: Settings,
    ) -> Self {
        let settings = deep_merge_settings(&initial_global, &initial_project);
        Self {
            storage: Arc::from(storage),
            global_settings: initial_global,
            project_settings: initial_project,
            settings,
            project_trusted: true,
            modified_fields: HashSet::new(),
            modified_nested_fields: HashMap::new(),
            modified_project_fields: HashSet::new(),
            modified_project_nested_fields: HashMap::new(),
            errors: Vec::new(),
        }
    }

    pub fn create(cwd: &str, agent_dir: Option<&str>) -> Self {
        let resolved_agent_dir = agent_dir
            .map(|d| d.to_string())
            .unwrap_or_else(|| config::get_agent_dir().to_string_lossy().to_string());
        let storage = Box::new(FileSettingsStorage::new(cwd, &resolved_agent_dir));
        Self::from_storage(storage)
    }

    pub fn from_storage(storage: Box<dyn SettingsStorage>) -> Self {
        let (global_settings, global_error) =
            Self::load_from_storage(&*storage, SettingsScope::Global);
        let (project_settings, project_error) =
            Self::load_from_storage(&*storage, SettingsScope::Project);

        let mut errors = Vec::new();
        if let Some(err) = global_error {
            errors.push(SettingsError {
                scope: SettingsScope::Global,
                message: err,
            });
        }
        if let Some(err) = project_error {
            errors.push(SettingsError {
                scope: SettingsScope::Project,
                message: err,
            });
        }

        let settings = deep_merge_settings(&global_settings, &project_settings);
        Self {
            storage: Arc::from(storage),
            global_settings,
            project_settings,
            settings,
            project_trusted: true,
            modified_fields: HashSet::new(),
            modified_nested_fields: HashMap::new(),
            modified_project_fields: HashSet::new(),
            modified_project_nested_fields: HashMap::new(),
            errors,
        }
    }

    fn load_from_storage(
        storage: &dyn SettingsStorage,
        scope: SettingsScope,
    ) -> (Settings, Option<String>) {
        // Use a two-step approach: first get the raw content, then parse it.
        // This avoids lifetime issues with capturing local variables in the closure.
        let raw_content: Option<String> = {
            let result = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
            let result_for_closure = result.clone();
            storage.with_lock(
                scope,
                Box::new(move |current| {
                    *result_for_closure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        current.map(|s| s.to_string());
                    None // don't write
                }),
            );
            // After with_lock returns, the closure (and result_for_closure) has been dropped.
            // result is now the only reference. Use lock().unwrap().take() to get the value.
            let x = result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            x
        };

        match raw_content {
            Some(content) => {
                // Parse JSON and migrate. A leading UTF-8 BOM is dropped first:
                // settings files written by other tools may carry one, and
                // `serde_json` rejects it (TS #8337 `stripBom`).
                let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
                match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(mut json) => {
                        migrate_settings(&mut json);
                        match serde_json::from_value::<Settings>(json) {
                            Ok(settings) => (settings, None),
                            Err(e) => (Settings::default(), Some(format!("Parse error: {}", e))),
                        }
                    }
                    Err(e) => (
                        Settings::default(),
                        Some(format!("JSON parse error: {}", e)),
                    ),
                }
            }
            None => (Settings::default(), None),
        }
    }

    // ========================================================================
    // Public getters
    // ========================================================================

    pub fn get_global_settings(&self) -> &Settings {
        &self.global_settings
    }

    pub fn get_project_settings(&self) -> &Settings {
        &self.project_settings
    }

    pub fn get_settings(&self) -> &Settings {
        &self.settings
    }

    pub fn get<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let json = serde_json::to_value(&self.settings).ok()?;
        json.get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    // ========================================================================
    // Project trust
    // ========================================================================

    pub fn is_project_trusted(&self) -> bool {
        self.project_trusted
    }

    pub fn set_project_trusted(&mut self, trusted: bool) {
        if self.project_trusted == trusted {
            return;
        }

        self.project_trusted = trusted;
        self.modified_project_fields.clear();
        self.modified_project_nested_fields.clear();

        if !trusted {
            self.project_settings = Settings::default();
            self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
            return;
        }

        let (project_settings, _error) =
            Self::load_from_storage(&*self.storage, SettingsScope::Project);
        self.project_settings = project_settings;
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
    }

    // ========================================================================
    // Mark modified fields (matching TS markModified / markProjectModified)
    // ========================================================================

    fn mark_modified(&mut self, field: &str, nested_key: Option<&str>) {
        self.modified_fields.insert(field.to_string());
        if let Some(nk) = nested_key {
            self.modified_nested_fields
                .entry(field.to_string())
                .or_default()
                .insert(nk.to_string());
        }
    }

    fn mark_project_modified(&mut self, field: &str, nested_key: Option<&str>) {
        self.modified_project_fields.insert(field.to_string());
        if let Some(nk) = nested_key {
            self.modified_project_nested_fields
                .entry(field.to_string())
                .or_default()
                .insert(nk.to_string());
        }
    }

    // ========================================================================
    // Persist (matching TS persistScopedSettings - only writes modified fields)
    // ========================================================================

    fn persist_scope(&self, scope: SettingsScope) {
        let (settings, modified_fields, modified_nested_fields) = match scope {
            SettingsScope::Global => (
                &self.global_settings,
                &self.modified_fields,
                &self.modified_nested_fields,
            ),
            SettingsScope::Project => (
                &self.project_settings,
                &self.modified_project_fields,
                &self.modified_project_nested_fields,
            ),
        };

        let settings_json =
            serde_json::to_value(settings).unwrap_or(serde_json::Value::Object(Default::default()));

        let storage = &self.storage;
        let scope_clone = scope.clone();
        let modified_fields_clone: HashSet<String> = modified_fields.clone();
        let modified_nested_fields_clone: HashMap<String, HashSet<String>> =
            modified_nested_fields.clone();

        storage.with_lock(
            scope_clone,
            Box::new(move |current| {
                // Parse current file content
                let current_file_settings: serde_json::Value = current
                    .and_then(|c| serde_json::from_str(c).ok())
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

                let mut merged = if let serde_json::Value::Object(map) = current_file_settings {
                    map
                } else {
                    serde_json::Map::new()
                };

                // Only overwrite modified fields
                if let serde_json::Value::Object(ref settings_map) = settings_json {
                    for field in &modified_fields_clone {
                        if let Some(value) = settings_map.get(field) {
                            // Nested merge: only overwrite modified sub-keys
                            if let (Some(nested_modified), Some(existing)) =
                                (modified_nested_fields_clone.get(field), merged.get(field))
                            {
                                if let (
                                    serde_json::Value::Object(existing_obj),
                                    serde_json::Value::Object(settings_obj),
                                ) = (existing, value)
                                {
                                    let mut merged_obj = existing_obj.clone();
                                    for nested_key in nested_modified {
                                        if let Some(nv) = settings_obj.get(nested_key) {
                                            merged_obj.insert(nested_key.clone(), nv.clone());
                                        }
                                    }
                                    merged.insert(
                                        field.clone(),
                                        serde_json::Value::Object(merged_obj),
                                    );
                                    continue;
                                }
                            }
                            merged.insert(field.clone(), value.clone());
                        }
                    }
                }

                Some(
                    serde_json::to_string_pretty(&serde_json::Value::Object(merged))
                        .unwrap_or_default(),
                )
            }),
        );
    }

    // ========================================================================
    // Set methods (matching TS set_global / set_project)
    // ========================================================================

    pub fn set_global(&mut self, key: &str, value: serde_json::Value) {
        let json = serde_json::to_value(&self.global_settings)
            .unwrap_or(serde_json::Value::Object(Default::default()));
        if let serde_json::Value::Object(mut map) = json {
            map.insert(key.to_string(), value);
            if let Ok(s) = serde_json::from_value(serde_json::Value::Object(map)) {
                self.global_settings = s;
            }
        }
        self.mark_modified(key, None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_project(&mut self, key: &str, value: serde_json::Value) {
        let json = serde_json::to_value(&self.project_settings)
            .unwrap_or(serde_json::Value::Object(Default::default()));
        if let serde_json::Value::Object(mut map) = json {
            map.insert(key.to_string(), value);
            if let Ok(s) = serde_json::from_value(serde_json::Value::Object(map)) {
                self.project_settings = s;
            }
        }
        self.mark_project_modified(key, None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Project);
    }

    // ========================================================================
    // Error handling
    // ========================================================================

    pub fn drain_errors(&mut self) -> Vec<SettingsError> {
        std::mem::take(&mut self.errors)
    }

    // ========================================================================
    // Overrides
    // ========================================================================

    pub fn apply_overrides(&mut self, overrides: &Settings) {
        self.settings = deep_merge_settings(&self.settings, overrides);
    }

    // ========================================================================
    // Reload
    // ========================================================================

    pub fn reload(&mut self) {
        let (global_settings, _) = Self::load_from_storage(&*self.storage, SettingsScope::Global);
        self.global_settings = global_settings;
        self.modified_fields.clear();
        self.modified_nested_fields.clear();

        let (project_settings, _) = Self::load_from_storage(&*self.storage, SettingsScope::Project);
        self.project_settings = project_settings;
        self.modified_project_fields.clear();
        self.modified_project_nested_fields.clear();

        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
    }

    // ========================================================================
    // Getter/setter methods matching TS SettingsManager API
    // ========================================================================

    // --- lastChangelogVersion ---

    pub fn get_last_changelog_version(&self) -> Option<&str> {
        self.settings.last_changelog_version.as_deref()
    }

    pub fn set_last_changelog_version(&mut self, version: &str) {
        self.global_settings.last_changelog_version = Some(version.to_string());
        self.mark_modified("lastChangelogVersion", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- sessionDir ---

    pub fn get_session_dir(&self) -> Option<String> {
        self.settings.session_dir.clone()
    }

    // --- defaultProvider / defaultModel ---

    pub fn get_default_provider(&self) -> Option<&str> {
        self.settings.default_provider.as_deref()
    }

    pub fn get_default_model(&self) -> Option<&str> {
        self.settings.default_model.as_deref()
    }

    /// Initial built-in tool selection (TS `getDefaultTools`), used when the
    /// caller does not pass an explicit `tools` allowlist. `None` = keep the
    /// default built-in set (read, bash, edit, write). Plain names replace the
    /// defaults; `+name` adds and `-name` removes one (TS
    /// `resolveDefaultTools`).
    pub fn get_default_tools(&self) -> Option<Vec<String>> {
        self.settings
            .default_tools
            .as_ref()
            .map(|tools| resolve_default_tools(tools))
    }

    /// Resolved initial built-in tool selection (TS
    /// `getDefaultTools() ?? DEFAULT_TOOL_NAMES`), used by the SDK when no
    /// `--tools` allowlist was given and by `reload()` when checking for newly
    /// added tools.
    pub fn resolved_default_tools(&self) -> Vec<String> {
        self.get_default_tools().unwrap_or_else(|| {
            DEFAULT_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect()
        })
    }

    pub fn set_default_tools(&mut self, tools: Option<Vec<String>>) {
        self.settings.default_tools = tools;
    }

    pub fn set_default_provider(&mut self, provider: &str) {
        self.global_settings.default_provider = Some(provider.to_string());
        self.mark_modified("defaultProvider", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_default_model(&mut self, model_id: &str) {
        self.global_settings.default_model = Some(model_id.to_string());
        self.mark_modified("defaultModel", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_default_model_and_provider(&mut self, provider: &str, model_id: &str) {
        self.global_settings.default_provider = Some(provider.to_string());
        self.global_settings.default_model = Some(model_id.to_string());
        self.mark_modified("defaultProvider", None);
        self.mark_modified("defaultModel", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- steeringMode ---

    pub fn get_steering_mode(&self) -> SteeringMode {
        self.settings.steering_mode.clone().unwrap_or_default()
    }

    pub fn set_steering_mode(&mut self, mode: SteeringMode) {
        self.global_settings.steering_mode = Some(mode);
        self.mark_modified("steeringMode", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- followUpMode ---

    pub fn get_follow_up_mode(&self) -> FollowUpMode {
        self.settings.follow_up_mode.clone().unwrap_or_default()
    }

    pub fn set_follow_up_mode(&mut self, mode: FollowUpMode) {
        self.global_settings.follow_up_mode = Some(mode);
        self.mark_modified("followUpMode", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- theme ---

    pub fn get_theme_setting(&self) -> Option<&str> {
        self.settings.theme.as_deref()
    }

    pub fn get_theme(&self) -> Option<&str> {
        let theme = self.settings.theme.as_deref()?;
        if theme.contains('/') {
            None
        } else {
            Some(theme)
        }
    }

    /// Prompt cache warming mode (TS `getCacheWarmingMode`): unknown or missing
    /// values fall back to the default `streaming`.
    pub fn get_cache_warming_mode(&self) -> CacheWarmingMode {
        self.global_settings.cache_warming.unwrap_or_default()
    }

    /// Persist the warming mode (TS `setCacheWarmingMode`). Global only.
    pub fn set_cache_warming_mode(&mut self, mode: CacheWarmingMode) {
        self.global_settings.cache_warming = Some(mode);
        self.mark_modified("cacheWarming", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_theme(&mut self, theme: &str) {
        self.global_settings.theme = Some(theme.to_string());
        self.mark_modified("theme", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- defaultThinkingLevel ---

    pub fn get_default_thinking_level(&self) -> Option<&str> {
        self.settings.default_thinking_level.as_deref()
    }

    /// Per-model default thinking level, keyed by `provider/modelId`
    /// (TS `getModelThinkingLevel`).
    pub fn get_model_thinking_level(&self, provider: &str, model_id: &str) -> Option<&str> {
        self.settings
            .model_thinking_levels
            .as_ref()?
            .get(&format!("{provider}/{model_id}"))
            .map(String::as_str)
    }

    /// All per-model thinking levels (TS `getAllModelThinkingLevels`).
    #[must_use]
    pub fn get_all_model_thinking_levels(&self) -> std::collections::HashMap<String, String> {
        self.settings
            .model_thinking_levels
            .clone()
            .unwrap_or_default()
    }

    /// Persist a per-model default thinking level (TS `setModelThinkingLevel`).
    pub fn set_model_thinking_level(&mut self, provider: &str, model_id: &str, level: &str) {
        self.global_settings
            .model_thinking_levels
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(format!("{provider}/{model_id}"), level.to_string());
        self.mark_modified("modelThinkingLevels", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    /// Drop a per-model default, removing the map when it becomes empty
    /// (TS `removeModelThinkingLevel`).
    pub fn remove_model_thinking_level(&mut self, provider: &str, model_id: &str) {
        let Some(levels) = self.global_settings.model_thinking_levels.as_mut() else {
            return;
        };
        levels.remove(&format!("{provider}/{model_id}"));
        if levels.is_empty() {
            self.global_settings.model_thinking_levels = None;
        }
        self.mark_modified("modelThinkingLevels", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_default_thinking_level(&mut self, level: &str) {
        self.global_settings.default_thinking_level = Some(level.to_string());
        self.mark_modified("defaultThinkingLevel", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- transport ---

    pub fn get_transport(&self) -> TransportSetting {
        self.settings.transport.clone().unwrap_or_default()
    }

    pub fn set_transport(&mut self, transport: TransportSetting) {
        self.global_settings.transport = Some(transport);
        self.mark_modified("transport", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- compaction ---

    pub fn get_compaction_enabled(&self) -> bool {
        self.settings
            .compaction
            .as_ref()
            .and_then(|c| c.enabled)
            .unwrap_or(true)
    }

    pub fn set_compaction_enabled(&mut self, enabled: bool) {
        let mut compaction = self.global_settings.compaction.clone().unwrap_or_default();
        compaction.enabled = Some(enabled);
        self.global_settings.compaction = Some(compaction);
        self.mark_modified("compaction", Some("enabled"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_compaction_reserve_tokens(&self) -> u64 {
        self.settings
            .compaction
            .as_ref()
            .and_then(|c| c.reserve_tokens)
            .unwrap_or(16384)
    }

    pub fn get_compaction_keep_recent_tokens(&self) -> u64 {
        self.settings
            .compaction
            .as_ref()
            .and_then(|c| c.keep_recent_tokens)
            .unwrap_or(20000)
    }

    pub fn get_compaction_settings(&self) -> CompactionSettings {
        self.settings.compaction.clone().unwrap_or_default()
    }

    // --- branchSummary ---

    pub fn get_branch_summary_settings(&self) -> BranchSummarySettings {
        self.settings.branch_summary.clone().unwrap_or_default()
    }

    pub fn get_branch_summary_skip_prompt(&self) -> bool {
        self.settings
            .branch_summary
            .as_ref()
            .and_then(|b| b.skip_prompt)
            .unwrap_or(false)
    }

    // --- retry ---

    pub fn get_retry_enabled(&self) -> bool {
        self.settings
            .retry
            .as_ref()
            .and_then(|r| r.enabled)
            .unwrap_or(true)
    }

    pub fn set_retry_enabled(&mut self, enabled: bool) {
        let mut retry = self.global_settings.retry.clone().unwrap_or_default();
        retry.enabled = Some(enabled);
        self.global_settings.retry = Some(retry);
        self.mark_modified("retry", Some("enabled"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_retry_settings(&self) -> RetrySettings {
        self.settings.retry.clone().unwrap_or_default()
    }

    /// Provider-request retry/timeout settings (match TS
    /// `getProviderRetrySettings`): `maxRetryDelayMs` defaults to 60s.
    pub fn get_provider_retry_settings(&self) -> ProviderRetrySettings {
        let provider = self
            .settings
            .retry
            .as_ref()
            .and_then(|retry| retry.provider.clone())
            .unwrap_or_default();
        ProviderRetrySettings {
            timeout_ms: provider.timeout_ms,
            max_retries: provider.max_retries,
            max_retry_delay_ms: Some(provider.max_retry_delay_ms.unwrap_or(60_000)),
        }
    }

    /// HTTP idle timeout in ms (match TS `getHttpIdleTimeoutMs`; 0 disables).
    pub fn get_http_idle_timeout_ms(&self) -> u64 {
        self.settings
            .http_idle_timeout_ms
            .unwrap_or(crate::core::http_dispatcher::DEFAULT_HTTP_IDLE_TIMEOUT_MS)
    }

    /// WebSocket connect timeout in ms (match TS `getWebSocketConnectTimeoutMs`).
    pub fn get_websocket_connect_timeout_ms(&self) -> Option<u64> {
        self.settings.websocket_connect_timeout_ms
    }

    // --- hideThinkingBlock ---

    pub fn get_hide_thinking_block(&self) -> bool {
        self.settings.hide_thinking_block.unwrap_or(false)
    }

    pub fn set_hide_thinking_block(&mut self, hide: bool) {
        self.global_settings.hide_thinking_block = Some(hide);
        self.mark_modified("hideThinkingBlock", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- showCacheMissNotices ---

    pub fn get_show_cache_miss_notices(&self) -> bool {
        self.settings.show_cache_miss_notices.unwrap_or(false)
    }

    pub fn set_show_cache_miss_notices(&mut self, show: bool) {
        self.global_settings.show_cache_miss_notices = Some(show);
        self.mark_modified("showCacheMissNotices", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- externalEditor ---

    pub fn get_external_editor_command(&self) -> Option<&str> {
        self.settings.external_editor.as_deref()
    }

    // --- shellPath ---

    pub fn get_shell_path(&self) -> Option<&str> {
        self.settings.shell_path.as_deref()
    }

    pub fn set_shell_path(&mut self, path: Option<String>) {
        self.global_settings.shell_path = path;
        self.mark_modified("shellPath", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- quietStartup ---

    pub fn get_quiet_startup(&self) -> bool {
        self.settings.quiet_startup.unwrap_or(false)
    }

    pub fn set_quiet_startup(&mut self, quiet: bool) {
        self.global_settings.quiet_startup = Some(quiet);
        self.mark_modified("quietStartup", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- defaultProjectTrust ---

    pub fn get_default_project_trust(&self) -> DefaultProjectTrust {
        self.global_settings
            .default_project_trust
            .clone()
            .unwrap_or(DefaultProjectTrust::Always)
    }

    pub fn set_default_project_trust(&mut self, trust: DefaultProjectTrust) {
        self.global_settings.default_project_trust = Some(trust);
        self.mark_modified("defaultProjectTrust", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- shellCommandPrefix ---

    pub fn get_shell_command_prefix(&self) -> Option<&str> {
        self.settings.shell_command_prefix.as_deref()
    }

    pub fn set_shell_command_prefix(&mut self, prefix: Option<String>) {
        self.global_settings.shell_command_prefix = prefix;
        self.mark_modified("shellCommandPrefix", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- npmCommand ---

    pub fn get_npm_command(&self) -> Option<&[String]> {
        self.settings.npm_command.as_deref()
    }

    pub fn set_npm_command(&mut self, command: Option<Vec<String>>) {
        self.global_settings.npm_command = command;
        self.mark_modified("npmCommand", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- collapseChangelog ---

    pub fn get_collapse_changelog(&self) -> bool {
        self.settings.collapse_changelog.unwrap_or(false)
    }

    pub fn set_collapse_changelog(&mut self, collapse: bool) {
        self.global_settings.collapse_changelog = Some(collapse);
        self.mark_modified("collapseChangelog", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- enableInstallTelemetry ---

    pub fn get_enable_install_telemetry(&self) -> bool {
        self.settings.enable_install_telemetry.unwrap_or(true)
    }

    pub fn set_enable_install_telemetry(&mut self, enabled: bool) {
        self.global_settings.enable_install_telemetry = Some(enabled);
        self.mark_modified("enableInstallTelemetry", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- enableAnalytics / trackingId ---

    pub fn get_enable_analytics(&self) -> bool {
        self.settings.enable_analytics.unwrap_or(false)
    }

    pub fn get_tracking_id(&self) -> Option<&str> {
        self.settings.tracking_id.as_deref()
    }

    pub fn set_enable_analytics(&mut self, enabled: bool) {
        self.global_settings.enable_analytics = Some(enabled);
        self.mark_modified("enableAnalytics", None);
        if enabled && self.global_settings.tracking_id.is_none() {
            self.global_settings.tracking_id = Some(uuid::Uuid::new_v4().to_string());
            self.mark_modified("trackingId", None);
        }
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- packages ---

    pub fn get_packages(&self) -> Vec<PackageSource> {
        self.settings.packages.clone().unwrap_or_default()
    }

    pub fn set_packages(&mut self, packages: Vec<PackageSource>) {
        self.global_settings.packages = Some(packages);
        self.mark_modified("packages", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    /// Get project-scoped packages (mirrors TS `getProjectSettings().packages`).
    pub fn get_project_packages(&self) -> Vec<PackageSource> {
        self.project_settings.packages.clone().unwrap_or_default()
    }

    /// Set project-scoped packages and persist (mirrors TS `setProjectPackages`).
    pub fn set_project_packages(&mut self, packages: Vec<PackageSource>) {
        self.project_settings.packages = Some(packages);
        self.mark_project_modified("packages", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Project);
    }

    // --- extensions ---

    pub fn get_extensions(&self) -> Vec<String> {
        self.settings.extensions.clone().unwrap_or_default()
    }

    /// Per-extension enable flags (`extensionsEnabled`). **Opt-in**: missing
    /// ids are disabled; callers only treat an explicit `true` as enabled.
    #[must_use]
    pub fn get_extensions_enabled(&self) -> HashMap<String, bool> {
        self.settings.extensions_enabled.clone().unwrap_or_default()
    }

    /// `web_search` backend configuration (`webSearch`), with the
    /// global/project scopes merged. Absent sections fall back to the
    /// extension's environment variables / built-in defaults.
    #[must_use]
    pub fn get_web_search_config(&self) -> WebSearchConfig {
        self.settings.web_search.clone().unwrap_or_default()
    }

    /// `web_fetch` backend configuration (`webFetch`), independent from
    /// `webSearch` (e.g. SearXNG for search + Crawl4AI for fetch).
    #[must_use]
    pub fn get_web_fetch_config(&self) -> WebFetchConfig {
        self.settings.web_fetch.clone().unwrap_or_default()
    }

    pub fn set_extensions(&mut self, extensions: Vec<String>) {
        self.global_settings.extensions = Some(extensions);
        self.mark_modified("extensions", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn set_project_extensions(&mut self, extensions: Vec<String>) {
        self.project_settings.extensions = Some(extensions);
        self.mark_project_modified("extensions", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Project);
    }

    // --- skills ---

    pub fn get_skills(&self) -> Vec<String> {
        self.settings.skills.clone().unwrap_or_default()
    }

    pub fn set_skills(&mut self, skills: Vec<String>) {
        self.global_settings.skills = Some(skills);
        self.mark_modified("skills", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- prompts ---

    pub fn get_prompts(&self) -> Vec<String> {
        self.settings.prompts.clone().unwrap_or_default()
    }

    pub fn set_prompts(&mut self, prompts: Vec<String>) {
        self.global_settings.prompts = Some(prompts);
        self.mark_modified("prompts", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- themes ---

    pub fn get_themes(&self) -> Vec<String> {
        self.settings.themes.clone().unwrap_or_default()
    }

    pub fn set_themes(&mut self, themes: Vec<String>) {
        self.global_settings.themes = Some(themes);
        self.mark_modified("themes", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- enableSkillCommands ---

    pub fn get_enable_skill_commands(&self) -> bool {
        self.settings.enable_skill_commands.unwrap_or(true)
    }

    pub fn set_enable_skill_commands(&mut self, enabled: bool) {
        self.global_settings.enable_skill_commands = Some(enabled);
        self.mark_modified("enableSkillCommands", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- thinkingBudgets ---

    pub fn get_thinking_budgets(&self) -> Option<&ThinkingBudgetsSettings> {
        self.settings.thinking_budgets.as_ref()
    }

    // --- terminal settings ---

    pub fn get_show_images(&self) -> bool {
        self.settings
            .terminal
            .as_ref()
            .and_then(|t| t.show_images)
            .unwrap_or(true)
    }

    pub fn set_show_images(&mut self, show: bool) {
        let mut terminal = self.global_settings.terminal.clone().unwrap_or_default();
        terminal.show_images = Some(show);
        self.global_settings.terminal = Some(terminal);
        self.mark_modified("terminal", Some("showImages"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_image_width_cells(&self) -> u32 {
        let width = self
            .settings
            .terminal
            .as_ref()
            .and_then(|t| t.image_width_cells);
        match width {
            Some(w) if w >= 1 => w,
            _ => 60,
        }
    }

    pub fn set_image_width_cells(&mut self, width: u32) {
        let w = std::cmp::max(1, width);
        let mut terminal = self.global_settings.terminal.clone().unwrap_or_default();
        terminal.image_width_cells = Some(w);
        self.global_settings.terminal = Some(terminal);
        self.mark_modified("terminal", Some("imageWidthCells"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_clear_on_shrink(&self) -> bool {
        if let Some(val) = self
            .settings
            .terminal
            .as_ref()
            .and_then(|t| t.clear_on_shrink)
        {
            return val;
        }
        // Fall back to env var (matching TS behavior)
        std::env::var("PI_CLEAR_ON_SHRINK").as_deref() == Ok("1")
    }

    pub fn set_clear_on_shrink(&mut self, enabled: bool) {
        let mut terminal = self.global_settings.terminal.clone().unwrap_or_default();
        terminal.clear_on_shrink = Some(enabled);
        self.global_settings.terminal = Some(terminal);
        self.mark_modified("terminal", Some("clearOnShrink"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_show_terminal_progress(&self) -> bool {
        self.settings
            .terminal
            .as_ref()
            .and_then(|t| t.show_terminal_progress)
            .unwrap_or(false)
    }

    pub fn set_show_terminal_progress(&mut self, enabled: bool) {
        let mut terminal = self.global_settings.terminal.clone().unwrap_or_default();
        terminal.show_terminal_progress = Some(enabled);
        self.global_settings.terminal = Some(terminal);
        self.mark_modified("terminal", Some("showTerminalProgress"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- image settings ---

    pub fn get_image_auto_resize(&self) -> bool {
        self.settings
            .images
            .as_ref()
            .and_then(|i| i.auto_resize)
            .unwrap_or(true)
    }

    pub fn set_image_auto_resize(&mut self, enabled: bool) {
        let mut images = self.global_settings.images.clone().unwrap_or_default();
        images.auto_resize = Some(enabled);
        self.global_settings.images = Some(images);
        self.mark_modified("images", Some("autoResize"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    pub fn get_block_images(&self) -> bool {
        self.settings
            .images
            .as_ref()
            .and_then(|i| i.block_images)
            .unwrap_or(false)
    }

    pub fn set_block_images(&mut self, blocked: bool) {
        let mut images = self.global_settings.images.clone().unwrap_or_default();
        images.block_images = Some(blocked);
        self.global_settings.images = Some(images);
        self.mark_modified("images", Some("blockImages"));
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- enabledModels ---

    pub fn get_enabled_models(&self) -> Option<&[String]> {
        self.settings.enabled_models.as_deref()
    }

    pub fn set_enabled_models(&mut self, patterns: Option<Vec<String>>) {
        self.global_settings.enabled_models = patterns;
        self.mark_modified("enabledModels", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- doubleEscapeAction ---

    pub fn get_double_escape_action(&self) -> DoubleEscapeAction {
        self.settings
            .double_escape_action
            .clone()
            .unwrap_or_default()
    }

    pub fn set_double_escape_action(&mut self, action: DoubleEscapeAction) {
        self.global_settings.double_escape_action = Some(action);
        self.mark_modified("doubleEscapeAction", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- treeFilterMode ---

    pub fn get_tree_filter_mode(&self) -> TreeFilterMode {
        let mode = self.settings.tree_filter_mode.clone();
        match mode {
            Some(m) => m,
            None => TreeFilterMode::Default,
        }
    }

    pub fn set_tree_filter_mode(&mut self, mode: TreeFilterMode) {
        self.global_settings.tree_filter_mode = Some(mode);
        self.mark_modified("treeFilterMode", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- showHardwareCursor ---

    pub fn get_show_hardware_cursor(&self) -> bool {
        if let Some(val) = self.settings.show_hardware_cursor {
            return val;
        }
        std::env::var("PI_HARDWARE_CURSOR").as_deref() == Ok("1")
    }

    pub fn set_show_hardware_cursor(&mut self, enabled: bool) {
        self.global_settings.show_hardware_cursor = Some(enabled);
        self.mark_modified("showHardwareCursor", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- fullscreenCopyOnSelect ---

    /// TS `settingsManager.getFullscreenCopyOnSelect()` (default `true`).
    pub fn get_fullscreen_copy_on_select(&self) -> bool {
        self.settings.fullscreen_copy_on_select.unwrap_or(true)
    }

    /// TS `settingsManager.setFullscreenCopyOnSelect()` — persisted in the
    /// global settings scope.
    pub fn set_fullscreen_copy_on_select(&mut self, enabled: bool) {
        self.global_settings.fullscreen_copy_on_select = Some(enabled);
        self.mark_modified("fullscreenCopyOnSelect", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- editorPaddingX ---

    pub fn get_editor_padding_x(&self) -> u32 {
        self.settings.editor_padding_x.unwrap_or(0)
    }

    pub fn set_editor_padding_x(&mut self, padding: u32) {
        let p = padding.clamp(0, 3);
        self.global_settings.editor_padding_x = Some(p);
        self.mark_modified("editorPaddingX", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- outputPad ---

    pub fn get_output_pad(&self) -> OutputPad {
        match self.settings.output_pad {
            Some(OutputPad::Zero) => OutputPad::Zero,
            _ => OutputPad::One,
        }
    }

    pub fn set_output_pad(&mut self, pad: OutputPad) {
        self.global_settings.output_pad = Some(pad);
        self.mark_modified("outputPad", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- autocompleteMaxVisible ---

    pub fn get_autocomplete_max_visible(&self) -> u32 {
        self.settings.autocomplete_max_visible.unwrap_or(5)
    }

    pub fn set_autocomplete_max_visible(&mut self, max_visible: u32) {
        let v = max_visible.clamp(3, 20);
        self.global_settings.autocomplete_max_visible = Some(v);
        self.mark_modified("autocompleteMaxVisible", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }

    // --- codeBlockIndent ---

    pub fn get_code_block_indent(&self) -> &str {
        self.settings
            .markdown
            .as_ref()
            .and_then(|m| m.code_block_indent.as_deref())
            .unwrap_or("  ")
    }

    // --- warnings ---

    pub fn get_warnings(&self) -> WarningSettings {
        self.settings.warnings.clone().unwrap_or_default()
    }

    pub fn set_warnings(&mut self, warnings: WarningSettings) {
        self.global_settings.warnings = Some(warnings);
        self.mark_modified("warnings", None);
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
        self.persist_scope(SettingsScope::Global);
    }
}

// ============================================================================
// Telemetry trait implementation
// ============================================================================

impl crate::core::telemetry::HasTelemetrySetting for SettingsManager {
    fn get_enable_install_telemetry(&self) -> bool {
        SettingsManager::get_enable_install_telemetry(self)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn test_deep_merge_settings() {
        let base = Settings {
            default_provider: Some("anthropic".to_string()),
            default_thinking_level: Some("medium".to_string()),
            ..Default::default()
        };

        let overlay = Settings {
            default_thinking_level: Some("high".to_string()),
            ..Default::default()
        };

        let merged = deep_merge_settings(&base, &overlay);
        assert_eq!(merged.default_provider, Some("anthropic".to_string()));
        assert_eq!(merged.default_thinking_level, Some("high".to_string()));
    }

    #[test]
    fn test_deep_merge_nested_objects() {
        let base = Settings {
            compaction: Some(CompactionSettings {
                model_overrides: None,
                enabled: Some(true),
                reserve_tokens: Some(1000),
                keep_recent_tokens: Some(500),
            }),
            ..Default::default()
        };

        let overlay = Settings {
            compaction: Some(CompactionSettings {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };

        let merged = deep_merge_settings(&base, &overlay);
        let c = merged.compaction.unwrap();
        assert!(!c.enabled.unwrap());
        assert_eq!(c.reserve_tokens, Some(1000)); // preserved from base
        assert_eq!(c.keep_recent_tokens, Some(500)); // preserved from base
    }

    /// `extensionsEnabled` merges per key across scopes: a project override for
    /// one extension must not drop the global flags for the others (a plain
    /// array override would). Protects the "project can override one built-in"
    /// behavior.
    #[test]
    fn test_extensions_enabled_merges_per_key() {
        let base = Settings {
            extensions_enabled: Some(HashMap::from([
                ("subagent".to_string(), true),
                ("web_search".to_string(), true),
            ])),
            ..Default::default()
        };
        let overlay = Settings {
            extensions_enabled: Some(HashMap::from([("subagent".to_string(), false)])),
            ..Default::default()
        };

        let merged = deep_merge_settings(&base, &overlay);
        let enabled = merged.extensions_enabled.expect("map");
        assert_eq!(enabled.get("subagent"), Some(&false));
        assert_eq!(
            enabled.get("web_search"),
            Some(&true),
            "project override must not drop other global keys"
        );
        // Missing id stays absent; callers treat it as disabled (opt-in).
        assert_eq!(enabled.get("nonexistent"), None);
    }

    /// The getter returns the merged map (empty when unset).
    #[test]
    fn test_get_extensions_enabled() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(
            storage,
            Settings {
                extensions_enabled: Some(HashMap::from([("web_search".to_string(), false)])),
                ..Default::default()
            },
            Settings::default(),
        );
        assert_eq!(mgr.get_extensions_enabled().get("web_search"), Some(&false));
    }

    /// `webSearch` 由 settings.json 的 camelCase 段解析，且全局/项目两层按外层
    /// 键浅合并：项目层只写 `provider` 时，全局的 `searxng`/`deepseek`/`ollama`
    /// 段保留。
    #[test]
    fn test_web_search_config_parses_and_merges() {
        let base: Settings = serde_json::from_value(serde_json::json!({
            "webSearch": {
                "provider": "auto",
                "deepseek": {
                    "baseUrl": "https://api.deepseek.com",
                    "apiKey": "${DEEPSEEK_API_KEY}"
                },
                "searxng": {
                    "baseUrl": "http://localhost:8080",
                    "language": "zh-CN",
                    "safeSearch": 1
                },
                "ollama": { "host": "http://localhost:11434" }
            }
        }))
        .expect("global settings parse");
        let overlay: Settings =
            serde_json::from_value(serde_json::json!({"webSearch": {"provider": "deepseek"}}))
                .expect("project settings parse");

        let merged = deep_merge_settings(&base, &overlay);
        let config = merged.web_search.expect("webSearch");
        assert_eq!(config.provider.as_deref(), Some("deepseek"));
        let deepseek = config.deepseek.expect("deepseek section kept");
        assert_eq!(
            deepseek.base_url.as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(deepseek.api_key.as_deref(), Some("${DEEPSEEK_API_KEY}"));
        let searxng = config.searxng.expect("searxng section kept");
        assert_eq!(searxng.base_url.as_deref(), Some("http://localhost:8080"));
        assert_eq!(searxng.language.as_deref(), Some("zh-CN"));
        assert_eq!(searxng.safe_search, Some(1));
        assert_eq!(
            config.ollama.expect("ollama section kept").host.as_deref(),
            Some("http://localhost:11434")
        );
    }

    /// `webFetch` 与 `webSearch` 彼此独立：搜索走 SearXNG、抓取走 Crawl4AI。
    #[test]
    fn test_web_fetch_config_parses_independently() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "webSearch": {
                "provider": "searxng",
                "searxng": { "baseUrl": "http://searx:8080" }
            },
            "webFetch": {
                "provider": "crawl4ai",
                "crawl4ai": {
                    "baseUrl": "http://crawl:11235",
                    "apiKey": "${CRAWL4AI_TOKEN}",
                    "filter": "bm25",
                    "query": "价格 参数"
                }
            }
        }))
        .expect("settings parse");
        let manager = SettingsManager::new(
            Box::new(InMemorySettingsStorage::new()),
            settings,
            Settings::default(),
        );

        let search = manager.get_web_search_config();
        assert_eq!(search.provider.as_deref(), Some("searxng"));
        assert!(search.searxng.is_some(), "搜索段不受 webFetch 影响");

        let fetch = manager.get_web_fetch_config();
        assert_eq!(fetch.provider.as_deref(), Some("crawl4ai"));
        let crawl4ai = fetch.crawl4ai.expect("crawl4ai section");
        assert_eq!(crawl4ai.base_url.as_deref(), Some("http://crawl:11235"));
        assert_eq!(crawl4ai.api_key.as_deref(), Some("${CRAWL4AI_TOKEN}"));
        assert_eq!(crawl4ai.filter.as_deref(), Some("bm25"));
        assert_eq!(crawl4ai.query.as_deref(), Some("价格 参数"));
    }

    /// 未配置 `webSearch` 时 getter 返回默认值（全部走环境变量/内置默认）。
    #[test]
    fn test_get_web_search_config_defaults_to_empty() {
        let manager = SettingsManager::new(
            Box::new(InMemorySettingsStorage::new()),
            Settings::default(),
            Settings::default(),
        );
        assert_eq!(manager.get_web_search_config(), WebSearchConfig::default());
        assert_eq!(manager.get_web_fetch_config(), WebFetchConfig::default());
    }

    #[test]
    fn test_in_memory_storage() {
        let storage = InMemorySettingsStorage::new();
        storage.with_lock(
            SettingsScope::Global,
            Box::new(|current| {
                assert!(current.is_none());
                Some(r#"{"defaultProvider":"anthropic"}"#.to_string())
            }),
        );

        storage.with_lock(
            SettingsScope::Global,
            Box::new(|current| {
                assert_eq!(current, Some(r#"{"defaultProvider":"anthropic"}"#));
                None
            }),
        );
    }

    #[test]
    fn test_default_project_trust_is_always_without_setting() {
        let manager = SettingsManager::new(
            Box::new(InMemorySettingsStorage::new()),
            Settings::default(),
            Settings::default(),
        );
        assert_eq!(
            manager.get_default_project_trust(),
            DefaultProjectTrust::Always
        );
    }

    #[test]
    fn test_settings_manager_in_memory() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(
            storage,
            Settings {
                default_provider: Some("anthropic".to_string()),
                ..Default::default()
            },
            Settings::default(),
        );

        assert_eq!(
            mgr.get_settings().default_provider.as_deref(),
            Some("anthropic")
        );

        mgr.set_default_thinking_level("high");
        assert_eq!(mgr.get_default_thinking_level(), Some("high"));
    }

    /// TS 0.84.2 `defaultTools`: the setting selects the initial built-in
    /// tool set; `get_default_tools` returns a clone so callers cannot
    /// mutate the stored value.
    #[test]
    fn test_default_tools_roundtrip() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(
            storage,
            Settings {
                default_tools: Some(vec!["read".to_string(), "bash".to_string()]),
                ..Default::default()
            },
            Settings::default(),
        );

        assert_eq!(
            mgr.get_default_tools(),
            Some(vec!["read".to_string(), "bash".to_string()])
        );
        // Not configured → None (default built-in set stays active).
        mgr.set_default_tools(None);
        assert_eq!(mgr.get_default_tools(), None);
    }

    /// TS `resolveDefaultTools`: `+name`/`-name` modify the default selection
    /// instead of replacing it, so `"defaultTools": ["+grep"]` enables grep on
    /// top of read/bash/edit/write.
    #[test]
    fn test_default_tools_modifiers_resolve_on_top_of_defaults() {
        let resolve = |entries: &[&str]| -> Vec<String> {
            super::resolve_default_tools(
                &entries.iter().map(|e| (*e).to_string()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            resolve(&["+grep", "+find", "+ls"]),
            vec!["read", "bash", "edit", "write", "grep", "find", "ls"]
        );
        assert_eq!(
            resolve(&["-bash", "+powershell"]),
            vec!["read", "edit", "write", "powershell"]
        );
        // Plain names replace the defaults; modifiers then apply in order.
        assert_eq!(resolve(&["read", "grep"]), vec!["read", "grep"]);
        assert_eq!(resolve(&["read", "+bash", "-read"]), vec!["bash"]);
        // Empty list disables every built-in tool.
        assert!(resolve(&[]).is_empty());
    }

    /// A modifier-only project list layers on top of the global selection
    /// (TS `mergeDefaultTools`); a plain project list replaces it.
    #[test]
    fn test_default_tools_project_modifiers_merge_into_global() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(
            storage,
            Settings {
                default_tools: Some(vec!["read".to_string(), "bash".to_string()]),
                ..Default::default()
            },
            Settings {
                default_tools: Some(vec!["+grep".to_string()]),
                ..Default::default()
            },
        );
        assert_eq!(
            mgr.get_default_tools(),
            Some(vec![
                "read".to_string(),
                "bash".to_string(),
                "grep".to_string()
            ])
        );

        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(
            storage,
            Settings {
                default_tools: Some(vec!["read".to_string(), "bash".to_string()]),
                ..Default::default()
            },
            Settings {
                default_tools: Some(vec!["grep".to_string()]),
                ..Default::default()
            },
        );
        assert_eq!(mgr.get_default_tools(), Some(vec!["grep".to_string()]));
    }

    #[test]
    fn test_settings_manager_project_override() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(
            storage,
            Settings {
                default_thinking_level: Some("medium".to_string()),
                ..Default::default()
            },
            Settings {
                default_thinking_level: Some("high".to_string()),
                ..Default::default()
            },
        );

        assert_eq!(mgr.get_default_thinking_level(), Some("high"));
    }

    #[test]
    fn test_settings_manager_file_storage() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        let cwd = dir.path().join("project");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        let storage = Box::new(FileSettingsStorage::new(
            cwd.to_str().unwrap(),
            agent_dir.to_str().unwrap(),
        ));

        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());
        mgr.set_default_provider("openai");

        let mgr2 =
            SettingsManager::create(cwd.to_str().unwrap(), Some(agent_dir.to_str().unwrap()));
        assert_eq!(
            mgr2.get_settings().default_provider.as_deref(),
            Some("openai")
        );
    }

    #[test]
    fn test_migrate_queue_mode() {
        let mut json = serde_json::json!({
            "queueMode": "all"
        });
        migrate_settings(&mut json);
        assert_eq!(
            json.get("steeringMode").and_then(|v| v.as_str()),
            Some("all")
        );
        assert!(json.get("queueMode").is_none());
    }

    #[test]
    fn test_migrate_websockets() {
        let mut json = serde_json::json!({
            "websockets": true
        });
        migrate_settings(&mut json);
        assert_eq!(
            json.get("transport").and_then(|v| v.as_str()),
            Some("websocket")
        );
        assert!(json.get("websockets").is_none());
    }

    #[test]
    fn test_migrate_skills_object() {
        let mut json = serde_json::json!({
            "skills": {
                "enableSkillCommands": false,
                "customDirectories": ["/path/to/skill"]
            }
        });
        migrate_settings(&mut json);
        assert_eq!(
            json.get("enableSkillCommands").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            json.get("skills")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1)
        );
    }

    #[test]
    fn test_migrate_retry_max_delay() {
        let mut json = serde_json::json!({
            "retry": {
                "maxDelayMs": 30000
            }
        });
        migrate_settings(&mut json);
        let retry = json.get("retry").and_then(|v| v.as_object()).unwrap();
        assert!(retry.get("maxDelayMs").is_none());
        let provider = retry.get("provider").and_then(|v| v.as_object()).unwrap();
        assert_eq!(
            provider.get("maxRetryDelayMs").and_then(|v| v.as_u64()),
            Some(30000)
        );
    }

    #[test]
    fn test_preserve_external_changes() {
        let storage = Box::new(InMemorySettingsStorage::new());

        // Pre-populate storage with settings
        storage.with_lock(
            SettingsScope::Global,
            Box::new(|_| Some(r#"{"theme":"dark","defaultModel":"claude-sonnet"}"#.to_string())),
        );

        let mut mgr = SettingsManager::from_storage(storage);

        // Simulate external edit: add enabledModels
        mgr.storage.with_lock(
            SettingsScope::Global,
            Box::new(|current| {
                let mut settings: serde_json::Value = current
                    .and_then(|c| serde_json::from_str(c).ok())
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                if let serde_json::Value::Object(ref mut map) = settings {
                    map.insert(
                        "enabledModels".to_string(),
                        serde_json::Value::Array(vec![
                            serde_json::Value::String("claude-opus-4-5".to_string()),
                            serde_json::Value::String("gpt-5.2-codex".to_string()),
                        ]),
                    );
                }
                Some(serde_json::to_string_pretty(&settings).unwrap_or_default())
            }),
        );

        // Change an unrelated setting
        mgr.set_default_thinking_level("high");

        // Verify enabledModels is preserved
        mgr.storage.with_lock(
            SettingsScope::Global,
            Box::new(|current| {
                let settings: serde_json::Value = current
                    .and_then(|c| serde_json::from_str(c).ok())
                    .unwrap_or(serde_json::Value::Null);
                let enabled_models = settings
                    .get("enabledModels")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len());
                assert_eq!(enabled_models, Some(2));
                assert_eq!(
                    settings
                        .get("defaultThinkingLevel")
                        .and_then(|v| v.as_str()),
                    Some("high")
                );
                assert_eq!(settings.get("theme").and_then(|v| v.as_str()), Some("dark"));
                assert_eq!(
                    settings.get("defaultModel").and_then(|v| v.as_str()),
                    Some("claude-sonnet")
                );
                None
            }),
        );
    }

    #[test]
    fn test_project_trust() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.is_project_trusted());

        mgr.set_project_trusted(false);
        assert!(!mgr.is_project_trusted());

        mgr.set_project_trusted(true);
        assert!(mgr.is_project_trusted());
    }

    #[test]
    fn test_steering_mode() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_steering_mode(), SteeringMode::OneAtATime);

        mgr.set_steering_mode(SteeringMode::All);
        assert_eq!(mgr.get_steering_mode(), SteeringMode::All);
    }

    #[test]
    fn test_compaction_settings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.get_compaction_enabled());
        assert_eq!(mgr.get_compaction_reserve_tokens(), 16384);
        assert_eq!(mgr.get_compaction_keep_recent_tokens(), 20000);

        mgr.set_compaction_enabled(false);
        assert!(!mgr.get_compaction_enabled());
    }

    /// A leading UTF-8 BOM on a settings file is ignored (TS #8337).
    #[test]
    fn test_settings_file_with_leading_bom() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            format!(
                "\u{FEFF}{}",
                serde_json::json!({"defaultModel": "global-model"})
            ),
        )
        .unwrap();

        let mgr = SettingsManager::create(
            dir.path().to_str().unwrap(),
            Some(agent_dir.to_str().unwrap()),
        );
        assert_eq!(
            mgr.get_default_model(),
            Some("global-model"),
            "a BOM must not hide the settings"
        );
    }

    /// `compaction.modelOverrides` parses from the settings file and reaches
    /// the runtime shape (TS `compaction.modelOverrides`).
    #[test]
    fn test_compaction_model_overrides_parse() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let global: Settings = serde_json::from_value(serde_json::json!({
            "compaction": {
                "reserveTokens": 16384,
                "keepRecentTokens": 20000,
                "modelOverrides": {
                    "anthropic/claude-sonnet-5": {
                        "reserveTokens": 4096,
                        "keepRecentTokens": 8000
                    }
                }
            }
        }))
        .unwrap();
        let mgr = SettingsManager::new(storage, global, Settings::default());

        let overrides = mgr
            .get_compaction_settings()
            .model_overrides
            .expect("overrides parsed");
        let entry = overrides
            .get("anthropic/claude-sonnet-5")
            .expect("entry keyed by provider/modelId");
        assert_eq!(entry.reserve_tokens, Some(4096));
        assert_eq!(entry.keep_recent_tokens, Some(8000));
        // The ordinary settings are untouched.
        assert_eq!(mgr.get_compaction_reserve_tokens(), 16384);
    }

    /// A retry delay cap configured in the settings file is honoured, and the
    /// default is the documented 60 seconds
    /// (TS `settings.retry.maxAgentDelayMs`).
    #[test]
    fn test_retry_max_agent_delay_defaults_and_override() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(storage, Settings::default(), Settings::default());
        assert_eq!(
            mgr.get_retry_settings().max_agent_delay_ms(),
            pi_ai::utils::retry::DEFAULT_MAX_AGENT_RETRY_DELAY_MS
        );

        let storage = Box::new(InMemorySettingsStorage::new());
        let global: Settings = serde_json::from_value(serde_json::json!({
            "retry": {"maxAgentDelayMs": 5000}
        }))
        .unwrap();
        let mgr = SettingsManager::new(storage, global, Settings::default());
        assert_eq!(mgr.get_retry_settings().max_agent_delay_ms(), 5000);
    }

    #[test]
    fn test_retry_settings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.get_retry_enabled());

        mgr.set_retry_enabled(false);
        assert!(!mgr.get_retry_enabled());
    }

    /// TS `fullscreenCopyOnSelect` defaults to `true` and persists to the
    /// global scope (the interactive TUI reads it once at startup).
    #[test]
    fn test_fullscreen_copy_on_select_setting() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());
        assert!(mgr.get_fullscreen_copy_on_select(), "defaults to true");

        // The serialized key is camelCase (used by interactive-mode settings).
        mgr.set_fullscreen_copy_on_select(false);
        assert!(!mgr.get_fullscreen_copy_on_select());
        assert_eq!(
            serde_json::to_value(mgr.get_global_settings())
                .ok()
                .and_then(|v| v.get("fullscreenCopyOnSelect").and_then(|v| v.as_bool())),
            Some(false)
        );
    }

    #[test]
    fn test_terminal_settings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.get_show_images());
        assert_eq!(mgr.get_image_width_cells(), 60);
        assert!(!mgr.get_clear_on_shrink());
        assert!(!mgr.get_show_terminal_progress());

        mgr.set_show_images(false);
        assert!(!mgr.get_show_images());

        mgr.set_image_width_cells(80);
        assert_eq!(mgr.get_image_width_cells(), 80);

        mgr.set_clear_on_shrink(true);
        assert!(mgr.get_clear_on_shrink());

        mgr.set_show_terminal_progress(true);
        assert!(mgr.get_show_terminal_progress());
    }

    #[test]
    fn test_image_settings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.get_image_auto_resize());
        assert!(!mgr.get_block_images());

        mgr.set_image_auto_resize(false);
        assert!(!mgr.get_image_auto_resize());

        mgr.set_block_images(true);
        assert!(mgr.get_block_images());
    }

    #[test]
    fn test_double_escape_action() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_double_escape_action(), DoubleEscapeAction::Tree);

        mgr.set_double_escape_action(DoubleEscapeAction::Fork);
        assert_eq!(mgr.get_double_escape_action(), DoubleEscapeAction::Fork);
    }

    #[test]
    fn test_tree_filter_mode() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_tree_filter_mode(), TreeFilterMode::Default);

        mgr.set_tree_filter_mode(TreeFilterMode::All);
        assert_eq!(mgr.get_tree_filter_mode(), TreeFilterMode::All);
    }

    #[test]
    fn test_editor_padding_x() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_editor_padding_x(), 0);

        mgr.set_editor_padding_x(2);
        assert_eq!(mgr.get_editor_padding_x(), 2);

        // Clamp to [0, 3]
        mgr.set_editor_padding_x(5);
        assert_eq!(mgr.get_editor_padding_x(), 3);
    }

    #[test]
    fn test_output_pad() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_output_pad(), OutputPad::One);

        mgr.set_output_pad(OutputPad::Zero);
        assert_eq!(mgr.get_output_pad(), OutputPad::Zero);
    }

    #[test]
    fn test_autocomplete_max_visible() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_autocomplete_max_visible(), 5);

        mgr.set_autocomplete_max_visible(10);
        assert_eq!(mgr.get_autocomplete_max_visible(), 10);

        // Clamp to [3, 20]
        mgr.set_autocomplete_max_visible(1);
        assert_eq!(mgr.get_autocomplete_max_visible(), 3);

        mgr.set_autocomplete_max_visible(30);
        assert_eq!(mgr.get_autocomplete_max_visible(), 20);
    }

    #[test]
    fn test_code_block_indent() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_code_block_indent(), "  ");
    }

    #[test]
    fn test_warnings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        let warnings = mgr.get_warnings();
        assert!(warnings.anthropic_extra_usage.is_none());

        mgr.set_warnings(WarningSettings {
            anthropic_extra_usage: Some(false),
        });
        let warnings = mgr.get_warnings();
        assert_eq!(warnings.anthropic_extra_usage, Some(false));
    }

    #[test]
    fn test_enable_analytics_generates_tracking_id() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(!mgr.get_enable_analytics());
        assert!(mgr.get_tracking_id().is_none());

        mgr.set_enable_analytics(true);
        assert!(mgr.get_enable_analytics());
        assert!(mgr.get_tracking_id().is_some());
    }

    #[test]
    fn test_theme() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert!(mgr.get_theme_setting().is_none());

        mgr.set_theme("dark");
        assert_eq!(mgr.get_theme_setting(), Some("dark"));
        assert_eq!(mgr.get_theme(), Some("dark"));

        // Theme with "/" should return None from get_theme()
        mgr.set_theme("some/path/theme");
        assert_eq!(mgr.get_theme_setting(), Some("some/path/theme"));
        assert_eq!(mgr.get_theme(), None);
    }

    #[test]
    fn test_follow_up_mode() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_follow_up_mode(), FollowUpMode::OneAtATime);

        mgr.set_follow_up_mode(FollowUpMode::All);
        assert_eq!(mgr.get_follow_up_mode(), FollowUpMode::All);
    }

    #[test]
    fn test_transport() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        assert_eq!(mgr.get_transport(), TransportSetting::Auto);

        mgr.set_transport(TransportSetting::Websocket);
        assert_eq!(mgr.get_transport(), TransportSetting::Websocket);
    }

    #[test]
    fn test_reload() {
        let storage = Box::new(InMemorySettingsStorage::new());

        // Pre-populate storage
        storage.with_lock(
            SettingsScope::Global,
            Box::new(|_| Some(r#"{"defaultProvider":"anthropic"}"#.to_string())),
        );

        let mut mgr = SettingsManager::from_storage(storage);
        assert_eq!(mgr.get_default_provider(), Some("anthropic"));

        // Change in memory
        mgr.set_default_provider("openai");
        assert_eq!(mgr.get_default_provider(), Some("openai"));

        // Simulate external change to storage
        mgr.storage.with_lock(
            SettingsScope::Global,
            Box::new(|_| Some(r#"{"defaultProvider":"anthropic"}"#.to_string())),
        );

        // Reload should restore from storage
        mgr.reload();
        assert_eq!(mgr.get_default_provider(), Some("anthropic"));
    }

    #[test]
    fn test_drain_errors() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mut mgr = SettingsManager::new(storage, Settings::default(), Settings::default());

        let errors = mgr.drain_errors();
        assert!(errors.is_empty());
    }

    #[test]
    fn test_output_pad_accepts_number_and_string() {
        // v0.87.1 stores `outputPad` as the number 0/1.
        let numeric: Settings =
            serde_json::from_value(serde_json::json!({"outputPad": 0})).unwrap();
        assert_eq!(numeric.output_pad, Some(OutputPad::Zero));

        // Hand-written string form still loads.
        let string: Settings =
            serde_json::from_value(serde_json::json!({"outputPad": "1"})).unwrap();
        assert_eq!(string.output_pad, Some(OutputPad::One));

        let serialized = serde_json::to_value(&numeric).unwrap();
        assert_eq!(serialized["outputPad"], serde_json::json!(0));
    }
}
