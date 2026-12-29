pub mod action_bus;
pub mod api;
pub mod dispatcher;
pub mod loader;
pub mod types;

pub use api::ResourcesDiscoverResult;
pub use api::{
    create_builtin_source_info, create_source_info, create_synthetic_source_info, SourceInfo,
    SourceOrigin, SourceScope,
};
pub use api::{
    ArgumentCompletionsFn, AutocompleteItem, CommandRegistration, CommandRegistry, EventPublisher,
    ExtensionContext, ExtensionRegistry, ExtensionUIContext, FlagRegistry, HookHandler, HookResult,
    HookRunner, RegisteredCommand, RegisteredFlag, RegisteredShortcut, RegisteredTool,
    RuntimeHandle, SendMessageOptions, SendUserMessageOptions, ShortcutRegistry, ToolCallOutput,
    ToolDefinition, ToolInfo, ToolRegistry,
};
pub use api::{ProjectTrustDecision, ProjectTrustResult, UserBashResult};

// Loader (runtime-agnostic discovery + cache). The factory-invocation half
// (loading TS/JS extension modules) is not implemented on main — see the
// `feat/bun-extension-compat` branch for the Bun subprocess runtime.
pub use loader::{
    discover_extension_paths, discover_extensions_in_dir, is_extension_file, read_pi_manifest,
    resolve_extension_entries, CacheToken, DiscoveredExtensions, ExtensionCache, PiManifest,
};

/// Wire payload for the extension `registerProvider` hook.
///
/// Mirrors the TS host call `runtime.registerProvider(providerId, config)`,
/// which receives the provider id separately from the config (the config's
/// `name` is only a display name).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterProviderPayload {
    provider_id: String,
    config: crate::core::model_registry::ProviderConfig,
}

/// Install the extension `registerProvider` hook on a runtime handle.
///
/// The payload is `{ "providerId": "...", "config": { ... } }`. Structurally
/// invalid registrations (bad payload shape, missing `api`/`baseUrl` for model
/// definitions) return an error instead of being silently dropped, matching TS
/// `validateExtensionProvider`, which throws.
pub fn install_register_provider_hook(
    handle: &mut RuntimeHandle,
    registry: crate::core::model_registry::ModelRegistry,
) {
    handle.register_provider = std::sync::Arc::new(move |payload| {
        let RegisterProviderPayload {
            provider_id,
            config,
        } = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        registry.register_provider(&provider_id, config)
    });
}

/// Stable ids of the built-in Rust extensions, used as keys in
/// `extensionsEnabled` (settings.json).
pub const BUILTIN_EXTENSION_IDS: [&str; 2] = ["subagent", "web_search"];

/// 解析 `webSearch` 配置：显式 `deepSeek.apiKey` 优先，否则回退到
/// runtime 的凭据解析（auth.json → models.json / 注册 provider → env）。
pub(crate) fn resolve_web_search_config(
    settings: &crate::core::settings_manager::SettingsManager,
    model_registry: &crate::core::model_registry::ModelRegistry,
) -> pi_extensions::web_search::WebSearchConfig {
    let mut web_search = settings.get_web_search_config();
    let configured_key = web_search
        .deepseek
        .as_ref()
        .and_then(|deepseek| deepseek.api_key.as_deref())
        // `${ENV}` / `!command` templates are resolved at use time.
        .and_then(crate::core::resolve_config_value::resolve_config_value);
    let api_key = configured_key.or_else(|| model_registry.get_api_key_for_provider("deepseek"));
    web_search
        .deepseek
        .get_or_insert_with(Default::default)
        .api_key = api_key;
    web_search
}

/// 构造内置 Rust 扩展 registry（subagent + web_search）。
///
/// `enable` 是 discovery 总开关（`--no-extensions`）：为 `false` 时返回
/// `None`，一个内置扩展都不注册。
///
/// `enabled` 是来自 settings `extensionsEnabled` 的逐扩展开关：
/// **内置扩展默认关闭**，只有显式写 `true` 才注册（opt-in）。
/// - id 缺失 → 不注册
/// - `true` → 注册
/// - `false` → 不注册（与缺失相同，但可显式覆盖上层 scope）
///
/// `web_search` / `web_fetch` 分别是 settings 的 `webSearch` / `webFetch` 段
/// （调用方已把 `ModelRuntime` 解析到的 DeepSeek 凭据填进 `deepseek.apiKey`），
/// 两个工具的后端各自独立选择。
///
/// `subagent` 默认使用 [`pi_extensions::subagent::ProcessSubagentRunner`]
/// （`pi --mode json` 子进程）；需要进程内执行时用
/// [`builtin_extension_registry_with_runner`] 注入执行器。
///
/// 全关时返回 `Some(空 registry)` 而非 `None`：discovery 仍然开着，只是没有
/// 任何内置扩展。
pub fn builtin_extension_registry(
    enable: bool,
    enabled: &std::collections::HashMap<String, bool>,
    web_search: &pi_extensions::web_search::WebSearchConfig,
    web_fetch: &pi_extensions::web_search::WebFetchConfig,
) -> Option<ExtensionRegistry> {
    build_builtin_extension_registry(enable, enabled, web_search, web_fetch, None)
}

/// 与 [`builtin_extension_registry`] 相同，但把 `subagent` 扩展注入到指定
/// 的 [`pi_extensions::subagent::SubagentRunner`]。
///
/// 宿主（例如 GUI）可用它把子 agent 改为进程内执行（如
/// [`crate::core::subagent_runner::SdkSubagentRunner`]），而不复刻
/// single/parallel/chain 编排与 `details` 结构。
pub fn builtin_extension_registry_with_runner(
    enable: bool,
    enabled: &std::collections::HashMap<String, bool>,
    web_search: &pi_extensions::web_search::WebSearchConfig,
    web_fetch: &pi_extensions::web_search::WebFetchConfig,
    subagent_runner: pi_extensions::subagent::BoxedSubagentRunner,
) -> Option<ExtensionRegistry> {
    build_builtin_extension_registry(
        enable,
        enabled,
        web_search,
        web_fetch,
        Some(subagent_runner),
    )
}

fn build_builtin_extension_registry(
    enable: bool,
    enabled: &std::collections::HashMap<String, bool>,
    web_search: &pi_extensions::web_search::WebSearchConfig,
    web_fetch: &pi_extensions::web_search::WebFetchConfig,
    subagent_runner: Option<pi_extensions::subagent::BoxedSubagentRunner>,
) -> Option<ExtensionRegistry> {
    if !enable {
        return None;
    }
    let is_enabled = |id: &str| enabled.get(id).copied().unwrap_or(false);
    let mut reg = ExtensionRegistry::new();
    if is_enabled("subagent") {
        let extension = match subagent_runner {
            Some(runner) => pi_extensions::subagent::SubagentExtension::new().with_runner(runner),
            None => pi_extensions::subagent::SubagentExtension::new(),
        };
        reg.register(Box::new(extension), create_builtin_source_info("subagent"));
    }
    if is_enabled("web_search") {
        reg.register(
            Box::new(pi_extensions::web_search::WebSearchExtension::from_configs(
                web_search, web_fetch,
            )),
            create_builtin_source_info("web_search"),
        );
    }
    Some(reg)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// 默认注册全部内置 Rust 扩展（subagent / web_search）——
    /// 需显式通过 `extensionsEnabled` 打开。
    #[test]
    fn test_builtin_extension_registry_enabled() {
        let enabled: std::collections::HashMap<String, bool> = BUILTIN_EXTENSION_IDS
            .iter()
            .map(|id| ((*id).to_string(), true))
            .collect();
        let reg =
            builtin_extension_registry(true, &enabled, &Default::default(), &Default::default())
                .expect("registry");
        let tools: Vec<&str> = reg.tools().iter().map(|t| t.name.as_str()).collect();
        for name in ["subagent", "web_search", "web_fetch"] {
            assert!(tools.contains(&name), "missing tool {name}: {tools:?}");
        }
        // 来源标注正确（create_builtin_source_info -> `<builtin:{name}>`）
        for t in reg.tools() {
            let expected = match t.name.as_str() {
                "subagent" => "<builtin:subagent>",
                "web_search" | "web_fetch" => "<builtin:web_search>",
                other => panic!("unexpected tool {other}"),
            };
            assert_eq!(t.source_info.path, expected);
        }
    }

    /// 内置扩展默认关闭：空的 `extensionsEnabled` 不注册任何扩展（opt-in）。
    #[test]
    fn test_builtin_extension_registry_defaults_to_disabled() {
        let reg = builtin_extension_registry(
            true,
            &std::collections::HashMap::new(),
            &Default::default(),
            &Default::default(),
        )
        .expect("registry");
        assert!(reg.tools().is_empty(), "built-ins must be opt-in");
        assert_eq!(reg.handler_count(), 0);
    }

    /// `extensionsEnabled` 可单独打开某个内置扩展，其余保持关闭（opt-in）。
    #[test]
    fn test_builtin_extension_registry_respects_enabled_map() {
        let mut enabled = std::collections::HashMap::new();
        enabled.insert("subagent".to_string(), true);
        let reg =
            builtin_extension_registry(true, &enabled, &Default::default(), &Default::default())
                .expect("registry");
        let tools: Vec<&str> = reg.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(tools.contains(&"subagent"), "subagent on: {tools:?}");
        assert!(!tools.contains(&"web_search"), "web_search off: {tools:?}");

        // 显式 false 与缺失等价，但可覆盖上层 scope 的 true。
        let mut disabled = std::collections::HashMap::new();
        disabled.insert("subagent".to_string(), false);
        let reg =
            builtin_extension_registry(true, &disabled, &Default::default(), &Default::default())
                .expect("registry");
        assert!(reg.tools().is_empty());
    }

    /// The extension `registerProvider` hook keys the registration by
    /// `providerId` (TS `pi.registerProvider(name, config)`) and installs the
    /// supplied models — previously the payload's `models` were dropped and
    /// `config.name` was misused as the provider id.
    #[test]
    fn test_install_register_provider_hook_registers_models() {
        let mut handle = RuntimeHandle::noop();
        let registry = crate::core::model_registry::ModelRegistry::new_with_models_path(
            vec![],
            std::path::Path::new("/nonexistent/models.json"),
        );
        install_register_provider_hook(&mut handle, registry.clone());

        (handle.register_provider)(serde_json::json!({
            "providerId": "corp",
            "config": {
                "name": "Corporate AI",
                "apiKey": "k",
                "api": "openai-responses",
                "baseUrl": "https://ai.corp.example",
                "models": [{
                    "id": "corp-1",
                    "name": "Corp 1",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": { "input": 0.0, "output": 0.0 },
                    "contextWindow": 1000,
                    "maxTokens": 100
                }]
            }
        }))
        .expect("hook must register the provider");

        assert!(registry.find("corp", "corp-1").is_some());
        assert!(registry.get_provider_config("corp").is_some());
        assert_eq!(
            registry
                .get_provider_config("corp")
                .and_then(|c| c.name)
                .as_deref(),
            Some("Corporate AI"),
            "config.name is a display name, not the provider id"
        );

        // Malformed payloads surface an error instead of being dropped.
        let error = (handle.register_provider)(serde_json::json!({"name": "legacy-shape"}))
            .expect_err("legacy payload must be rejected");
        assert!(error.contains("providerId"), "unexpected error: {error}");
    }
}
