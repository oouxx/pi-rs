use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use pi_agent_core::pi_ai_types::Model;

use crate::config;
use pi_agent_core::pi_ai_types::find_env_keys;
use pi_agent_core::pi_ai_types::get_env_api_key;

use serde::Deserialize;

/// Resolver consulted for API-key resolution (auth.json), matching TS `getAuth`.
type ApiKeyResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct ModelRegistry {
    /// Model list, shared across clones so registrations made through an
    /// extension hook are visible to the session holding another clone
    /// (TS keeps one `ModelRuntime` instance per session).
    models: Arc<RwLock<Arc<Vec<Model>>>>,
    /// `provider -> model id -> index in models` for O(1) `find`.
    model_index: Arc<RwLock<HashMap<String, HashMap<String, usize>>>>,
    registered_providers: Arc<RwLock<HashMap<String, ProviderConfig>>>,
    /// Provider configs loaded from models.json (provider-level settings like baseUrl, apiKey, headers, etc.)
    models_json_providers: Arc<RwLock<HashMap<String, ProviderConfig>>>,
    /// Models that extension registrations replaced, kept so
    /// `unregister_provider` can restore the previous layer
    /// (match TS `recomputeProvider` restoring built-ins).
    replaced_models: Arc<RwLock<HashMap<String, Vec<Model>>>>,
    /// Path of the models.json file, kept for hot reload (match TS #6999).
    models_path: Option<std::path::PathBuf>,
    /// Credential resolver consulted for API-key resolution, matching TS
    /// `getAuth` (auth.json is the canonical place GUI-set keys live).
    api_key_resolver: Option<ApiKeyResolver>,
    /// Shared credential store (TS `ModelRuntime` owns its auth storage).
    /// When set, it is consulted before the file resolver so runtime API keys
    /// (`setRuntimeApiKey`) and stored `/login` keys are honored.
    auth_storage: Option<Arc<std::sync::Mutex<crate::core::auth_storage::AuthStorage>>>,
    /// Last refresh/composition error (TS `ModelRuntime.getError`).
    last_error: Arc<RwLock<Option<String>>>,
}

impl Clone for ModelRegistry {
    fn clone(&self) -> Self {
        Self {
            models: Arc::clone(&self.models),
            model_index: Arc::clone(&self.model_index),
            registered_providers: Arc::clone(&self.registered_providers),
            models_json_providers: Arc::clone(&self.models_json_providers),
            replaced_models: Arc::clone(&self.replaced_models),
            models_path: self.models_path.clone(),
            api_key_resolver: self.api_key_resolver.clone(),
            auth_storage: self.auth_storage.clone(),
            last_error: Arc::clone(&self.last_error),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub auth_header: Option<bool>,
    /// Models to register. When present this **replaces** all existing models
    /// for the provider (match TS `applyExtension`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ProviderModelConfig>>,
}

/// A model definition supplied through `pi.registerProvider`
/// (match TS `ProviderModelConfig`).
///
/// Field requirements mirror the TS type: `api`/`baseUrl` may be inherited
/// from the provider config or the model being replaced, everything else is
/// required so a malformed registration fails loudly instead of registering a
/// half-configured model.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelConfig {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<HashMap<String, Option<String>>>,
    pub input: Vec<String>,
    pub cost: pi_agent_core::pi_ai_types::ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    /// `inputLimits` (TS `ModelInputLimits`): provider input limits +
    /// cache-safe image resize profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<pi_agent_core::pi_ai_types::ModelInputLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<pi_agent_core::pi_ai_types::ModelCompat>,
}

/// Resolve the model defaults used when a definition omits `api`/`baseUrl`.
///
/// Matches TS `findModelDefaults`: same id, then same api, then the first
/// `openai-completions` model, then the first model overall.
fn find_model_defaults<'a>(
    models: &'a [Model],
    model_id: &str,
    api: Option<&str>,
) -> Option<&'a Model> {
    models
        .iter()
        .find(|m| m.id == model_id)
        .or_else(|| api.and_then(|api| models.iter().find(|m| m.api == api)))
        .or_else(|| models.iter().find(|m| m.api == "openai-completions"))
        .or_else(|| models.first())
}

/// Input for registering a provider, matching the original ProviderConfigInput interface.
#[derive(Debug, Clone, Default)]
pub struct ProviderConfigInput {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub auth_header: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ModelRegistryEntry {
    pub model: Model,
    pub provider_config: Option<ProviderConfig>,
}

/// Merge a re-registration over the previously stored config: defined values
/// win, `None` keeps the previous value (match TS `ModelRuntime.registerProvider`).
fn merge_provider_config(previous: &ProviderConfig, next: ProviderConfig) -> ProviderConfig {
    ProviderConfig {
        name: next.name.or_else(|| previous.name.clone()),
        base_url: next.base_url.or_else(|| previous.base_url.clone()),
        api_key: next.api_key.or_else(|| previous.api_key.clone()),
        api: next.api.or_else(|| previous.api.clone()),
        headers: next.headers.or_else(|| previous.headers.clone()),
        auth_header: next.auth_header.or(previous.auth_header),
        models: next.models.or_else(|| previous.models.clone()),
    }
}

fn build_model_index(models: &[Model]) -> HashMap<String, HashMap<String, usize>> {
    let mut index: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for (i, model) in models.iter().enumerate() {
        index
            .entry(model.provider.clone())
            .or_default()
            .insert(model.id.clone(), i);
    }
    index
}

impl ModelRegistry {
    pub fn new(builtin_models: Vec<Model>) -> Self {
        let mut models = builtin_models;
        let models_path = config::get_models_path();
        let models_json_providers = Self::load_models_from_path(&mut models, &models_path, None);
        let model_index = build_model_index(&models);
        Self {
            models: Arc::new(RwLock::new(Arc::new(models))),
            model_index: Arc::new(RwLock::new(model_index)),
            registered_providers: Arc::new(RwLock::new(HashMap::new())),
            models_json_providers: Arc::new(RwLock::new(models_json_providers)),
            replaced_models: Arc::new(RwLock::new(HashMap::new())),
            models_path: Some(models_path),
            api_key_resolver: None,
            auth_storage: None,
            last_error: Arc::new(RwLock::new(None)),
        }
    }

    /// Attach a credential resolver (auth.json) so API-key resolution can
    /// consult keys set via the GUI / `/login` (match TS `getAuth`).
    pub fn set_api_key_resolver(&mut self, resolver: ApiKeyResolver) {
        self.api_key_resolver = Some(resolver);
    }

    /// Wire the `auth.json` credential resolver. Required for stored `/login`
    /// keys to participate in auth checks (`has_configured_auth` /
    /// `get_available`) and request resolution (`get_api_key_and_headers`).
    /// The file is read fresh on each lookup so keys stored after session
    /// creation are seen.
    pub fn wire_auth_resolver(&mut self, auth_path: std::path::PathBuf) {
        self.set_api_key_resolver(Arc::new(move |provider| {
            let storage = crate::core::auth_storage::AuthStorage::create(auth_path.clone());
            storage
                .get(provider)
                .and_then(|credential| match credential {
                    crate::core::auth_storage::AuthCredential::ApiKey {
                        key: Some(key),
                        env,
                    } => crate::core::resolve_config_value::resolve_config_value_with_env(
                        key,
                        env.as_ref(),
                    ),
                    _ => None,
                })
        }));
    }

    /// Resolve a stored API key: the shared auth storage (runtime override or
    /// stored credential) first, then the attached file resolver.
    fn resolved_stored_key(&self, provider: &str) -> Option<String> {
        if let Some(storage) = &self.auth_storage {
            if let Some(key) = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stored_api_key(provider)
            {
                return Some(key);
            }
        }
        self.api_key_resolver.as_ref().and_then(|r| r(provider))
    }

    /// Attach a shared credential store (TS `ModelRuntime` auth storage).
    pub fn set_auth_storage(
        &mut self,
        storage: Arc<std::sync::Mutex<crate::core::auth_storage::AuthStorage>>,
    ) {
        self.auth_storage = Some(storage);
    }

    /// TS `ModelRuntime.setRuntimeApiKey`: an in-memory API-key override that is
    /// not persisted.
    pub fn set_runtime_api_key(&self, provider: &str, api_key: String) {
        if let Some(storage) = &self.auth_storage {
            storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_runtime_api_key(provider, api_key);
        }
    }

    /// TS `ModelRuntime.removeRuntimeApiKey`.
    pub fn remove_runtime_api_key(&self, provider: &str) {
        if let Some(storage) = &self.auth_storage {
            storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove_runtime_api_key(provider);
        }
    }

    /// TS `ModelRuntime.listCredentials`: providers with a stored credential.
    #[must_use]
    pub fn list_credentials(&self) -> Vec<String> {
        self.auth_storage
            .as_ref()
            .map(|storage| {
                storage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .list_credentials()
            })
            .unwrap_or_default()
    }

    /// TS `ModelRuntime.getProviderAuthStatus`.
    #[must_use]
    pub fn get_provider_auth_status(
        &self,
        provider: &str,
    ) -> crate::core::auth_storage::AuthStatus {
        if let Some(storage) = &self.auth_storage {
            storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_auth_status(provider)
        } else {
            crate::core::auth_storage::AuthStatus {
                configured: self.is_provider_configured(provider),
                source: None,
                label: None,
            }
        }
    }

    /// TS `ModelRuntime.streamSimple`: resolve provider auth, then stream.
    pub async fn stream_simple(
        &self,
        model: &Model,
        context: &pi_agent_core::pi_ai_types::Context,
        mut options: pi_agent_core::pi_ai_types::SimpleStreamOptions,
    ) -> Result<pi_agent_core::pi_ai::utils::event_stream::AssistantMessageEventStream, String>
    {
        let auth = self.get_api_key_and_headers(model).await?;
        if !auth.ok {
            return Err(auth.error);
        }
        if options.base.api_key.is_none() {
            options.base.api_key = Some(auth.api_key);
        }
        if let Some(headers) = auth.headers {
            options.base.headers = Some(headers);
        }
        Ok(pi_agent_core::pi_ai::stream::stream_simple(
            model,
            context,
            Some(options),
        ))
    }

    /// TS `ModelRuntime.completeSimple`.
    pub async fn complete_simple(
        &self,
        model: &Model,
        context: &pi_agent_core::pi_ai_types::Context,
        options: pi_agent_core::pi_ai_types::SimpleStreamOptions,
    ) -> Result<pi_agent_core::pi_ai_types::AssistantMessage, String> {
        self.stream_simple(model, context, options)
            .await?
            .result()
            .await
    }

    /// Create a new ModelRegistry with models from a specific models.json path.
    ///
    /// Unlike [`Self::new`], this does not read `models.json` from the global
    /// agent directory, so embedders (and tests) can point at a custom agent
    /// directory without touching process environment variables.
    pub fn new_with_models_path(builtin_models: Vec<Model>, models_path: &std::path::Path) -> Self {
        let mut models = builtin_models;
        let models_json_providers = Self::load_models_from_path(&mut models, models_path, None);
        let model_index = build_model_index(&models);
        Self {
            models: Arc::new(RwLock::new(Arc::new(models))),
            model_index: Arc::new(RwLock::new(model_index)),
            registered_providers: Arc::new(RwLock::new(HashMap::new())),
            models_json_providers: Arc::new(RwLock::new(models_json_providers)),
            replaced_models: Arc::new(RwLock::new(HashMap::new())),
            models_path: Some(models_path.to_path_buf()),
            api_key_resolver: None,
            auth_storage: None,
            last_error: Arc::new(RwLock::new(None)),
        }
    }

    /// Reload models.json configuration (TS 0.84 `ModelRegistry.refresh()`,
    /// #6999 + `ModelsRefreshOptions`/`ModelsRefreshResult`): re-reads the
    /// models.json file and upserts its models into the registry, so updated
    /// config (baseUrl/compat/new models) takes effect without a restart.
    /// `options.providers` restricts the refresh to the listed provider IDs
    /// (unknown/static providers are ignored); a cancelled `options.signal`
    /// short-circuits with `aborted: true`; load errors are surfaced in
    /// `errors` instead of being discarded.
    pub async fn refresh(&self, options: Option<&ModelsRefreshOptions>) -> ModelsRefreshResult {
        let result = self.refresh_inner(options).await;
        let error = if result.errors.is_empty() {
            None
        } else {
            Some(
                result
                    .errors
                    .iter()
                    .map(|(provider, message)| format!("Provider \"{provider}\": {message}"))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        };
        *self
            .last_error
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
        result
    }

    /// TS `ModelRuntime.getError`. pi-rs only records refresh/composition
    /// errors (config load errors are surfaced through `refresh`'s `errors`).
    #[must_use]
    pub fn get_error(&self) -> Option<String> {
        self.last_error
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn refresh_inner(&self, options: Option<&ModelsRefreshOptions>) -> ModelsRefreshResult {
        let mut result = ModelsRefreshResult::default();
        if let Some(rx) = options.and_then(|o| o.signal.as_ref()) {
            if *rx.borrow() {
                result.aborted = true;
                return result;
            }
        }
        let provider_filter = options
            .and_then(|o| o.providers.as_ref())
            .map(|p| p.iter().cloned().collect::<HashSet<_>>());
        let Some(path) = self.models_path.clone() else {
            return result;
        };
        if !path.exists() {
            result.errors.insert(
                "_models.json".to_string(),
                "models.json does not exist".to_string(),
            );
            return result;
        }
        let mut models = (*self
            .models
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
        .as_ref()
        .clone();
        let providers = Self::load_models_from_path(&mut models, &path, provider_filter.as_ref());
        if let Some(rx) = options.and_then(|o| o.signal.as_ref()) {
            if *rx.borrow() {
                result.aborted = true;
                return result;
            }
        }
        let mut models_guard = self
            .models
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .model_index
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = build_model_index(&models);
        *models_guard = Arc::new(models);
        let mut providers_guard = self
            .models_json_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Provider-filtered refresh: merge only the refreshed entries so
        // unlisted providers keep their previous configuration.
        if let Some(filter) = provider_filter.as_ref() {
            for (pid, cfg) in providers {
                if filter.contains(&pid) {
                    providers_guard.insert(pid, cfg);
                }
            }
        } else {
            *providers_guard = providers;
        }
        result
    }

    pub fn builtin_models_list() -> Vec<Model> {
        // Try to load from pi-ai generated models first (they have correct base_url, etc.)
        let pi_models = get_pi_ai_models();
        if !pi_models.is_empty() {
            return pi_models;
        }
        // Fall back to hardcoded models
        builtin_models()
    }

    pub fn find(&self, provider: &str, model_id: &str) -> Option<Model> {
        let models = self.models_snapshot();
        let index = self
            .model_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = *index.get(provider)?.get(model_id)?;
        models.get(idx).cloned()
    }

    /// Shared snapshot of all models (cheap Arc clone; callers that only read
    /// should prefer this over [`ModelRegistry::get_models`]).
    pub fn models_snapshot(&self) -> Arc<Vec<Model>> {
        self.models
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_models(&self) -> Vec<Model> {
        self.models_snapshot().as_ref().clone()
    }

    /// Merge remote-catalog models for a provider into the registry: replace
    /// same-id models, append new ones (match TS `mergeModels`).
    pub fn upsert_models(&self, provider: &str, models: &[Model]) -> usize {
        let mut models_lock = self
            .models
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut list = (**models_lock).clone();
        let mut changed = 0;
        for model in models {
            if model.provider != provider {
                continue;
            }
            let existing = list
                .iter_mut()
                .find(|m| m.provider == provider && m.id == model.id);
            match existing {
                Some(m) => {
                    if *m != *model {
                        *m = model.clone();
                        changed += 1;
                    }
                }
                None => {
                    list.push(model.clone());
                    changed += 1;
                }
            }
        }
        if changed > 0 {
            *self
                .model_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = build_model_index(&list);
            *models_lock = Arc::new(list);
        }
        changed
    }

    pub fn get_models_for_provider(&self, provider: &str) -> Vec<Model> {
        let models = self.models_snapshot();
        models
            .iter()
            .filter(|m| m.provider == provider)
            .cloned()
            .collect()
    }

    pub fn get_providers(&self) -> Vec<String> {
        let models = self.models_snapshot();
        let mut providers: Vec<String> = models.iter().map(|m| m.provider.clone()).collect();
        providers.sort();
        providers.dedup();
        providers
    }

    pub fn get_available(&self) -> Vec<Model> {
        let models = self.models_snapshot();
        models
            .iter()
            .filter(|m| self.has_configured_auth(m))
            .cloned()
            .collect()
    }

    pub fn has_configured_auth(&self, model: &Model) -> bool {
        self.is_provider_configured(&model.provider)
    }

    /// Whether a provider has complete auth configuration
    /// (match TS `Models.checkAuth` → `ModelRuntime.hasConfiguredAuth`).
    pub fn is_provider_configured(&self, provider: &str) -> bool {
        // 对齐 TS `Models.checkAuth`：经 `ApiKeyAuth.resolve` 判定配置，因此
        // `ANTHROPIC_AUTH_TOKEN` 等“发现层”变量也算已配置（`get_env_api_key`
        // 会跳过它，不能用于配置判定）。
        if find_env_keys(provider, None).is_some() {
            return true;
        }
        // Stored credentials (auth.json) count as configured auth.
        if self.resolved_stored_key(provider).is_some() {
            return true;
        }
        // Check registered providers (from register_provider calls)
        let providers = self
            .registered_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = providers.get(provider) {
            if config.api_key.is_some() {
                return true;
            }
            // 对齐 TS:provider 未声明 authHeader（不需要 Authorization）时
            // 无凭据也可用（如本地端点），请求时不会附加认证头。
            if config.auth_header != Some(true) {
                return true;
            }
        }
        // Check models.json provider configs
        let json_providers = self
            .models_json_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = json_providers.get(provider) {
            if config.api_key.is_some() {
                return true;
            }
            if config.auth_header != Some(true) {
                return true;
            }
        }
        false
    }

    /// Check if the model uses OAuth authentication, matching the original isUsingOAuth().
    ///
    /// The Rust port does not implement the OAuth login flow
    /// (`AuthStorage::login` returns "not yet implemented" and
    /// `get_oauth_provider` returns `None`), so no provider can be configured
    /// with OAuth credentials — always `false`. (TS checks the auth snapshot's
    /// credential type; the `!has_key` heuristic previously used here was
    /// wrong: it classified every keyless provider as OAuth.)
    pub fn is_using_oauth(&self, _model: &Model) -> bool {
        false
    }

    /// Get API key for a provider (match TS `resolveProviderAuth` precedence:
    /// stored credential > configured (`models.json` / registered) key > env).
    pub fn get_api_key_for_provider(&self, provider: &str) -> Option<String> {
        // Stored credential (auth.json) wins over ambient env (TS
        // `resolveProviderAuth`: stored credential before ambient).
        if let Some(key) = self.resolved_stored_key(provider) {
            return Some(key);
        }
        // Check registered providers (from register_provider calls)
        let providers = self
            .registered_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = providers.get(provider) {
            if let Some(key) = &config.api_key {
                // `${ENV}` template resolution (match TS ConfigValue).
                if let Some(resolved) = crate::core::resolve_config_value::resolve_config_value(key)
                {
                    return Some(resolved);
                }
            }
        }
        drop(providers);

        // Check models.json provider configs
        let json_providers = self
            .models_json_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = json_providers.get(provider) {
            if let Some(key) = &config.api_key {
                if let Some(resolved) = crate::core::resolve_config_value::resolve_config_value(key)
                {
                    return Some(resolved);
                }
            }
        }
        drop(json_providers);

        // Ambient env is the lowest-priority fallback.
        get_env_api_key(provider, None)
    }

    pub async fn get_api_key_and_headers(&self, model: &Model) -> Result<ApiKeyResult, String> {
        // TS `resolveProviderAuth` order: stored credential > configured
        // (`models.json` / registered provider) key > ambient env.
        let mut api_key = self.resolved_stored_key(&model.provider);
        let mut headers: HashMap<String, String> = HashMap::new();
        // Whether the provider requires an Authorization header (models.json
        // `authHeader`, matching TS `resolveCompatibilityRequestConfig`).
        let mut needs_auth_header = false;

        // Check registered providers first (higher priority)
        let providers = self
            .registered_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = providers.get(&model.provider) {
            if api_key.is_none() {
                // models.json / registered `apiKey` supports `${ENV}` templates
                // (match TS ConfigValue).
                api_key = config
                    .api_key
                    .as_deref()
                    .and_then(crate::core::resolve_config_value::resolve_config_value);
            }
            if let Some(ref config_headers) = config.headers {
                headers.extend(config_headers.clone());
            }
            if config.auth_header == Some(true) {
                needs_auth_header = true;
            }
        }
        drop(providers);

        // Then check models.json provider configs (lower priority)
        let json_providers = self
            .models_json_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = json_providers.get(&model.provider) {
            if api_key.is_none() {
                api_key = config
                    .api_key
                    .as_deref()
                    .and_then(crate::core::resolve_config_value::resolve_config_value);
            }
            if let Some(ref config_headers) = config.headers {
                headers.extend(config_headers.clone());
            }
            if config.auth_header == Some(true) {
                needs_auth_header = true;
            }
        }
        drop(json_providers);

        // Ambient env is the lowest-priority fallback.
        if api_key.is_none() {
            api_key = get_env_api_key(&model.provider, None);
        }

        match api_key {
            Some(key) => Ok(ApiKeyResult {
                ok: true,
                api_key: key,
                headers: if headers.is_empty() {
                    None
                } else {
                    Some(headers)
                },
                error: String::new(),
            }),
            None => {
                // 对齐 TS getApiKeyAndHeaders：无凭据时只有 provider 声明了
                // `authHeader: true`（需要 Authorization）才报错；否则放行，
                // 不带认证头请求（本地端点，如 Ollama localhost）。
                if needs_auth_header {
                    Ok(ApiKeyResult {
                        ok: false,
                        api_key: String::new(),
                        headers: None,
                        error: format!(
                            "No API key configured for provider '{}'. Set the appropriate environment variable or configure it via /login.",
                            model.provider
                        ),
                    })
                } else {
                    Ok(ApiKeyResult {
                        ok: true,
                        api_key: String::new(),
                        headers: if headers.is_empty() {
                            None
                        } else {
                            Some(headers)
                        },
                        error: String::new(),
                    })
                }
            }
        }
    }

    /// Register a provider config (extension `pi.registerProvider`, `--api-key`).
    ///
    /// Re-registering merges defined values over the previous registration and
    /// keeps previously defined fields (match TS `ModelRuntime.registerProvider`).
    ///
    /// When the merged config carries `models`, they **replace** every model
    /// currently registered for the provider (match TS `applyExtension`; the
    /// replaced models are restored by [`ModelRegistry::unregister_provider`]).
    /// Without `models`, a provider-level `baseUrl` is applied to the
    /// provider's existing models.
    ///
    /// Returns an error for structurally invalid registrations (missing `api`
    /// or `baseUrl`, match TS `validateExtensionProvider` / `applyExtension`).
    pub fn register_provider(
        &self,
        provider_name: &str,
        config: ProviderConfig,
    ) -> Result<(), String> {
        // Re-registration merges defined values over the stored config
        // (TS: `const effective = { ...previous }; for (value of config) if
        // (value !== undefined) effective[key] = value`).
        let config = {
            let providers = self
                .registered_providers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match providers.get(provider_name) {
                Some(previous) => merge_provider_config(previous, config),
                None => config,
            }
        };

        // Build (and validate) the model list before mutating any state so a
        // rejected registration leaves the registry untouched, like TS
        // `validateExtensionProvider` which throws before publishing.
        let replacement = match config.models.as_ref() {
            Some(definitions) => {
                Some(self.build_extension_models(provider_name, &config, definitions)?)
            }
            None => None,
        };

        // Snapshot the provider's original models once so `unregister_provider`
        // can restore them (TS `recomposeProvider`). Only the first snapshot is
        // kept: later re-registrations resolve defaults against the original layer.
        if replacement.is_some() || config.base_url.is_some() {
            let already_snapshotted = self
                .replaced_models
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(provider_name);
            if !already_snapshotted {
                let snapshot: Vec<Model> = self
                    .models_snapshot()
                    .iter()
                    .filter(|m| m.provider == provider_name)
                    .cloned()
                    .collect();
                self.replaced_models
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(provider_name.to_string(), snapshot);
            }
        }

        if let Some(models) = replacement {
            let mut current = self
                .models
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut list = (**current).clone();
            list.retain(|m| m.provider != provider_name);
            list.extend(models);
            *self
                .model_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = build_model_index(&list);
            *current = Arc::new(list);
        } else if let Some(ref base_url) = config.base_url {
            let mut current = self
                .models
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut list = (**current).clone();
            for model in list.iter_mut().filter(|m| m.provider == provider_name) {
                model.base_url = base_url.clone();
            }
            *current = Arc::new(list);
        }

        self.registered_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_name.to_string(), config);
        Ok(())
    }

    /// Build the models for an extension registration, resolving `api` and
    /// `baseUrl` from the model definition, then the provider config, then the
    /// defaults model of the layer being replaced (match TS `applyExtension` +
    /// `findModelDefaults`).
    fn build_extension_models(
        &self,
        provider_name: &str,
        config: &ProviderConfig,
        definitions: &[ProviderModelConfig],
    ) -> Result<Vec<Model>, String> {
        let previous: Vec<Model> = {
            let replaced = self
                .replaced_models
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(snapshot) = replaced.get(provider_name) {
                snapshot.clone()
            } else {
                drop(replaced);
                self.models_snapshot()
                    .iter()
                    .filter(|m| m.provider == provider_name)
                    .cloned()
                    .collect()
            }
        };

        definitions
            .iter()
            .map(|definition| {
                let defaults = find_model_defaults(
                    &previous,
                    &definition.id,
                    definition.api.as_deref().or(config.api.as_deref()),
                );
                let api = definition
                    .api
                    .clone()
                    .or_else(|| config.api.clone())
                    .or_else(|| defaults.map(|m| m.api.clone()))
                    .ok_or_else(|| {
                        format!(
                            "Provider {provider_name}, model {}: no \"api\" specified. Set at provider or model level.",
                            definition.id
                        )
                    })?;
                let base_url = definition
                    .base_url
                    .clone()
                    .or_else(|| config.base_url.clone())
                    .or_else(|| defaults.map(|m| m.base_url.clone()))
                    .ok_or_else(|| {
                        format!(
                            "Provider {provider_name}: \"baseUrl\" is required when defining custom models."
                        )
                    })?;
                Ok(Model {
                    input_limits: definition.input_limits.clone(),
                    prompt_cache: None,
                    id: definition.id.clone(),
                    name: definition.name.clone(),
                    api,
                    provider: provider_name.to_string(),
                    base_url,
                    reasoning: definition.reasoning,
                    thinking_level_map: definition.thinking_level_map.clone(),
                    input: definition.input.clone(),
                    cost: definition.cost.clone(),
                    context_window: definition.context_window,
                    max_tokens: definition.max_tokens,
                    sampling_params: definition.sampling_params.clone(),
                    // TS `applyExtension` clears model-level headers for
                    // extension-registered models.
                    headers: None,
                    compat: definition.compat.clone(),
                })
            })
            .collect()
    }

    /// Unregister a provider registered via [`ModelRegistry::register_provider`],
    /// restoring the models it replaced (match TS `unregisterProvider`).
    pub fn unregister_provider(&self, provider_name: &str) {
        self.registered_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider_name);
        let restored = self
            .replaced_models
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider_name);
        if let Some(previous) = restored {
            let mut current = self
                .models
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut list = (**current).clone();
            list.retain(|m| m.provider != provider_name);
            list.extend(previous);
            *self
                .model_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = build_model_index(&list);
            *current = Arc::new(list);
        }
    }

    /// Get the config for a registered provider (from `register_provider`).
    #[must_use]
    pub fn get_provider_config(&self, provider_name: &str) -> Option<ProviderConfig> {
        let providers = self
            .registered_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        providers.get(provider_name).cloned()
    }

    /// List all registered provider names (from `register_provider`).
    #[must_use]
    pub fn get_registered_providers(&self) -> Vec<String> {
        let providers = self
            .registered_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        providers.keys().cloned().collect()
    }

    /// TS `ModelRuntime.getRegisteredProviderIds`.
    pub fn get_registered_provider_ids(&self) -> Vec<String> {
        self.get_registered_providers()
    }

    /// TS `ModelRuntime.getAvailableSnapshot` (synchronous available snapshot).
    pub fn get_available_snapshot(&self) -> Vec<Model> {
        self.get_available()
    }

    /// TS `ModelRuntime.getModel`.
    pub fn get_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        self.find(provider, model_id)
    }

    /// TS `ModelRuntime.isUsingSubscription`: OAuth-backed and the provider is
    /// marked subscription-backed (pi-rs: Kimi Coding; OAuth itself is not
    /// implemented, see DEVIATIONS).
    pub fn is_using_subscription(&self, model: &Model) -> bool {
        model.provider == "kimi-coding" || self.is_using_oauth(model)
    }

    fn load_models_from_path(
        models: &mut Vec<Model>,
        models_path: &std::path::Path,
        provider_filter: Option<&HashSet<String>>,
    ) -> HashMap<String, ProviderConfig> {
        if !models_path.exists() {
            return HashMap::new();
        }
        match std::fs::read_to_string(models_path) {
            Ok(content) => match serde_json::from_str::<ModelsConfig>(&content) {
                Ok(file) => {
                    let mut provider_configs = HashMap::new();
                    for (provider_name, provider_def) in file.providers {
                        // Provider-filtered refresh: unlisted providers are
                        // ignored (TS `ModelsRefreshOptions.providers`).
                        if let Some(filter) = provider_filter {
                            if !filter.contains(&provider_name) {
                                continue;
                            }
                        }
                        // Store provider-level config
                        let provider_config = ProviderConfig {
                            name: provider_def.name.clone(),
                            base_url: provider_def.base_url.clone(),
                            api_key: provider_def.api_key.clone(),
                            api: provider_def.api.clone(),
                            headers: provider_def.headers.as_ref().map(|h| {
                                let mut m = HashMap::new();
                                apply_headers_with_deletions(&mut m, h);
                                m
                            }),
                            auth_header: provider_def.auth_header,
                            // models.json models are applied to the model list
                            // directly; the config keeps provider-level settings.
                            models: None,
                        };
                        provider_configs.insert(provider_name.clone(), provider_config);

                        // Apply provider-level baseUrl and compat to existing built-in models for this provider
                        if let Some(ref base_url) = provider_def.base_url {
                            for model in models.iter_mut() {
                                if model.provider == provider_name {
                                    model.base_url = base_url.clone();
                                }
                            }
                        }
                        if let Some(ref compat) = provider_def.compat {
                            for model in models.iter_mut() {
                                if model.provider == provider_name {
                                    model.compat = Some(compat.clone());
                                }
                            }
                        }

                        // Create models from the provider's models array
                        if let Some(ref model_defs) = provider_def.models {
                            for model_def in model_defs {
                                let api = model_def
                                    .api
                                    .clone()
                                    .or_else(|| provider_def.api.clone())
                                    .unwrap_or_default();
                                let base_url = model_def
                                    .base_url
                                    .clone()
                                    .or_else(|| provider_def.base_url.clone())
                                    .unwrap_or_default();
                                let name = model_def
                                    .name
                                    .clone()
                                    .unwrap_or_else(|| model_def.id.clone());

                                // Check if this model already exists (by id) in the list
                                let existing_idx = models.iter().position(|m| {
                                    m.provider == provider_name && m.id == model_def.id
                                });

                                let new_model = Model {
                                    input_limits: model_def.input_limits.clone(),
                                    prompt_cache: None,
                                    id: model_def.id.clone(),
                                    name,
                                    api,
                                    provider: provider_name.clone(),
                                    base_url,
                                    reasoning: model_def.reasoning.unwrap_or(false),
                                    thinking_level_map: model_def.thinking_level_map.clone(),
                                    input: model_def
                                        .input
                                        .clone()
                                        .unwrap_or_else(|| vec!["text".to_string()]),
                                    cost: pi_agent_core::pi_ai_types::ModelCost {
                                        input: model_def
                                            .cost
                                            .as_ref()
                                            .map(|c| c.input)
                                            .unwrap_or(0.0),
                                        output: model_def
                                            .cost
                                            .as_ref()
                                            .map(|c| c.output)
                                            .unwrap_or(0.0),
                                        cache_read: model_def
                                            .cost
                                            .as_ref()
                                            .map(|c| c.cache_read)
                                            .unwrap_or(0.0),
                                        cache_write: model_def
                                            .cost
                                            .as_ref()
                                            .map(|c| c.cache_write)
                                            .unwrap_or(0.0),
                                        tiers: vec![],
                                    },
                                    context_window: model_def.context_window.unwrap_or(128000),
                                    max_tokens: model_def.max_tokens.unwrap_or(16384),
                                    sampling_params: model_def.sampling_params.clone(),
                                    headers: model_def.headers.as_ref().map(|h| {
                                        let mut m = HashMap::new();
                                        apply_headers_with_deletions(&mut m, h);
                                        m
                                    }),
                                    compat: model_def.compat.clone(),
                                };

                                if let Some(idx) = existing_idx {
                                    // Replace existing model (TS behavior: models.json models override built-in)
                                    models[idx] = new_model;
                                } else {
                                    models.push(new_model);
                                }
                            }
                        }

                        // Apply modelOverrides
                        if let Some(ref overrides) = provider_def.model_overrides {
                            for (model_id, override_def) in overrides {
                                if let Some(model) = models
                                    .iter_mut()
                                    .find(|m| m.provider == provider_name && m.id == *model_id)
                                {
                                    if let Some(ref name) = override_def.name {
                                        model.name = name.clone();
                                    }
                                    if let Some(reasoning) = override_def.reasoning {
                                        model.reasoning = reasoning;
                                    }
                                    if let Some(ref thinking_level_map) =
                                        override_def.thinking_level_map
                                    {
                                        let mut merged =
                                            model.thinking_level_map.clone().unwrap_or_default();
                                        for (k, v) in thinking_level_map {
                                            merged.insert(k.clone(), v.clone());
                                        }
                                        model.thinking_level_map = Some(merged);
                                    }
                                    if let Some(ref input) = override_def.input {
                                        model.input = input.clone();
                                    }
                                    if let Some(ref cost) = override_def.cost {
                                        if let Some(v) = cost.input {
                                            model.cost.input = v;
                                        }
                                        if let Some(v) = cost.output {
                                            model.cost.output = v;
                                        }
                                        if let Some(v) = cost.cache_read {
                                            model.cost.cache_read = v;
                                        }
                                        if let Some(v) = cost.cache_write {
                                            model.cost.cache_write = v;
                                        }
                                    }
                                    if let Some(ctx) = override_def.context_window {
                                        model.context_window = ctx;
                                    }
                                    // TS provider-composer: override samplingParams
                                    // merge over the model defaults key by key.
                                    if let Some(ref sp) = override_def.sampling_params {
                                        let mut merged =
                                            model.sampling_params.clone().unwrap_or_default();
                                        for (k, v) in sp {
                                            merged.insert(k.clone(), v.clone());
                                        }
                                        model.sampling_params = Some(merged);
                                    }
                                    if let Some(mt) = override_def.max_tokens {
                                        model.max_tokens = mt;
                                    }
                                    if let Some(ref headers) = override_def.headers {
                                        let mut merged = model.headers.clone().unwrap_or_default();
                                        apply_headers_with_deletions(&mut merged, headers);
                                        model.headers = Some(merged);
                                    }
                                    if let Some(ref compat) = override_def.compat {
                                        model.compat = Some(compat.clone());
                                    }
                                }
                            }
                        }
                    }
                    return provider_configs;
                }
                Err(e) => {
                    eprintln!("Warning: Failed to parse models.json: {}", e);
                }
            },
            Err(e) => {
                eprintln!("Warning: Failed to read models.json: {}", e);
            }
        }
        HashMap::new()
    }
}

/// Apply a header map with `string | null` semantics (TS 0.84
/// `ProviderHeaders`): `None` values are header-deletion markers that remove
/// the header from the target map; `Some` values are inserted. This prevents
/// placeholder auth headers (e.g. an OpenAI credential configured for a
/// Cloudflare gateway) from ever reaching the wire.
pub(crate) fn apply_headers_with_deletions(
    target: &mut HashMap<String, String>,
    source: &HashMap<String, Option<String>>,
) {
    for (name, value) in source {
        match value {
            Some(v) => {
                target.insert(name.clone(), v.clone());
            }
            None => {
                target.remove(name);
            }
        }
    }
}

/// TS 0.84 `ModelsRefreshOptions`: restrict the refresh to specific
/// provider IDs (unknown/static providers are ignored). `signal` cancels the
/// refresh and is reflected in the result's `aborted` flag.
#[derive(Debug, Clone, Default)]
pub struct ModelsRefreshOptions {
    /// Restrict refresh to these provider IDs.
    pub providers: Option<Vec<String>>,
    /// Cancellation signal; when aborted, `refresh` returns early with
    /// `aborted: true` instead of discarding the cancellation.
    pub signal: Option<tokio::sync::watch::Receiver<bool>>,
}

/// TS 0.84 `ModelsRefreshResult`: provider errors are surfaced (not
/// discarded) alongside the abort state.
#[derive(Debug, Clone, Default)]
pub struct ModelsRefreshResult {
    pub aborted: bool,
    /// Per-provider errors (keyed by provider id; a models.json load failure
    /// is reported under `"_models.json"`).
    pub errors: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ApiKeyResult {
    pub ok: bool,
    pub api_key: String,
    pub headers: Option<HashMap<String, String>>,
    pub error: String,
}

// ============================================================================
// models.json deserialization structs (aligned with TS ModelConfig schema)
// ============================================================================

/// Top-level structure: { "providers": { "name": { ... } } }
#[derive(Debug, Deserialize)]
struct ModelsConfig {
    providers: HashMap<String, ProviderDefinition>,
}

/// Per-provider config, matching TS ProviderConfigSchema
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderDefinition {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    headers: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    auth_header: Option<bool>,
    #[serde(default)]
    models: Option<Vec<ModelDefinition>>,
    #[serde(default)]
    model_overrides: Option<HashMap<String, ModelOverrideDefinition>>,
    #[serde(default)]
    compat: Option<pi_agent_core::pi_ai_types::ModelCompat>,
}

/// Per-model definition, matching TS ModelDefinitionSchema
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelDefinition {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    thinking_level_map: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default)]
    cost: Option<ModelCostDef>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    headers: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    /// `inputLimits` (TS `ModelInputLimits`): provider input limits +
    /// cache-safe image resize profile.
    input_limits: Option<pi_agent_core::pi_ai_types::ModelInputLimits>,
    #[serde(default)]
    compat: Option<pi_agent_core::pi_ai_types::ModelCompat>,
}

/// Per-model override, matching TS ModelOverrideSchema
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelOverrideDefinition {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    thinking_level_map: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default)]
    cost: Option<ModelOverrideCostDef>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    headers: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    compat: Option<pi_agent_core::pi_ai_types::ModelCompat>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelCostDef {
    #[serde(default)]
    input: f64,
    #[serde(default)]
    output: f64,
    #[serde(default)]
    cache_read: f64,
    #[serde(default)]
    cache_write: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelOverrideCostDef {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
}

/// Load models from the pi-ai generated model registry.
/// These models have correct base_url, names, etc. from the build-time generated data.
fn get_pi_ai_models() -> Vec<Model> {
    let providers = pi_agent_core::pi_ai::models::get_providers();
    let mut models = Vec::new();
    for provider in &providers {
        for m in pi_agent_core::pi_ai::models::get_models(provider) {
            // Clone the model verbatim: reconstructing field-by-field silently
            // dropped `compat`, `cost.tiers` and `sampling_params` from the
            // generated catalog (breaking max_tokens field, thinking format,
            // affinity headers, pricing tiers, …).
            models.push(m);
        }
    }
    models
}

pub fn builtin_models() -> Vec<Model> {
    vec![Model {
        input_limits: None,
        prompt_cache: None,
        provider: "test-provider-xyz".into(),
        api: "openai-completions".into(),
        id: "free".into(),
        context_window: 128000,
        max_tokens: 16384,
        sampling_params: None,
        cost: pi_agent_core::pi_ai_types::ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: vec![],
        },
        reasoning: false,
        name: String::new(),
        base_url: String::new(),
        thinking_level_map: None,
        input: vec!["text".to_string()],
        headers: None,
        compat: None,
    }]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn test_model_registry_find() {
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let registry = ModelRegistry::new(ModelRegistry::builtin_models_list());
        let model = registry.find("anthropic", "claude-sonnet-4-6");
        assert!(model.is_some());
        let m = model.unwrap();
        assert_eq!(m.id, "claude-sonnet-4-6");
        assert_eq!(m.provider, "anthropic");
        assert!(m.reasoning);
    }

    /// TS `ModelRuntime.setRuntimeApiKey` / `removeRuntimeApiKey` /
    /// `getProviderAuthStatus` / `listCredentials`.
    #[test]
    fn runtime_api_key_and_auth_status() {
        let dir = tempfile::tempdir().unwrap();
        let storage = std::sync::Arc::new(std::sync::Mutex::new(
            crate::core::auth_storage::AuthStorage::create(dir.path().join("auth.json")),
        ));
        let mut registry = ModelRegistry::new(vec![]);
        registry.set_auth_storage(storage);

        assert!(!registry.get_provider_auth_status("acme").configured);
        assert!(registry.list_credentials().is_empty());

        registry.set_runtime_api_key("acme", "secret".into());
        let status = registry.get_provider_auth_status("acme");
        assert!(status.configured);
        assert_eq!(status.source.as_deref(), Some("runtime"));
        assert!(registry.is_provider_configured("acme"));

        registry.remove_runtime_api_key("acme");
        assert!(!registry.get_provider_auth_status("acme").configured);
    }

    /// TS `ModelRuntime` accessor parity: `getModel`, `getAvailableSnapshot`,
    /// `getRegisteredProviderIds`, `isUsingSubscription`.
    #[test]
    fn runtime_accessors_align_with_ts() {
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let registry = ModelRegistry::new(ModelRegistry::builtin_models_list());
        assert!(registry
            .get_model("anthropic", "claude-sonnet-4-6")
            .is_some());
        let _snapshot = registry.get_available_snapshot();
        let _ids = registry.get_registered_provider_ids();

        let base = registry.find("anthropic", "claude-sonnet-4-6").unwrap();
        let mut kimi = base.clone();
        kimi.provider = "kimi-coding".to_string();
        assert!(
            registry.is_using_subscription(&kimi),
            "kimi-coding is subscription-backed"
        );
        let mut plain = base.clone();
        plain.provider = "anthropic".to_string();
        assert!(!registry.is_using_subscription(&plain));
    }

    /// 回归：`/model` 切换后立即发消息不能 panic。
    /// 旧实现手工构造 Model 时 `api` 为空串，`pi_ai::stream::resolve_api_provider`
    /// 会对空 api `panic!`。从 registry 解析出的模型必须带非空 `api`，
    /// 才能被 pi-ai 的 provider 分发正常处理。
    #[test]
    fn test_registry_model_has_nonempty_api() {
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let registry = ModelRegistry::new(ModelRegistry::builtin_models_list());
        for model in registry.get_models() {
            assert!(
                !model.api.is_empty(),
                "model {}/{} resolved from registry must have a non-empty `api` (empty api panics in pi_ai::stream::resolve_api_provider)",
                model.provider,
                model.id
            );
        }
    }

    #[test]
    fn test_model_registry_providers() {
        // Register built-in providers so pi-ai models are available
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let registry = ModelRegistry::new(ModelRegistry::builtin_models_list());
        let providers = registry.get_providers();
        assert!(providers.contains(&"anthropic".to_string()));
        assert!(providers.contains(&"openai".to_string()));
        assert!(providers.contains(&"deepseek".to_string()));
    }

    #[test]
    fn test_model_registry_models_for_provider() {
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let registry = ModelRegistry::new(ModelRegistry::builtin_models_list());
        let models = registry.get_models_for_provider("openai");
        assert!(!models.is_empty());
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"gpt-4o"));
    }

    #[test]
    fn test_builtin_models_count() {
        pi_agent_core::pi_ai::providers::register_builtins::register_built_in_api_providers();
        let models = ModelRegistry::builtin_models_list();
        assert!(models.len() >= 10);
    }

    #[test]
    fn test_models_json_provider_config() {
        let tmp_dir = std::env::temp_dir().join("pi-rs-test-models-json");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let models_path = tmp_dir.join("models.json");
        let json_content = r#"{
            "providers": {
                "ollama": {
                    "name": "Ollama",
                    "baseUrl": "http://localhost:11434/v1",
                    "api": "openai-completions",
                    "models": [
                        {
                            "id": "llama3.2",
                            "contextWindow": 128000,
                            "maxTokens": 8192,
                            "reasoning": false,
                            "cost": { "input": 0, "output": 0 }
                        },
                        {
                            "id": "deepseek-r1:7b",
                            "contextWindow": 128000,
                            "maxTokens": 8192,
                            "reasoning": true,
                            "cost": { "input": 0, "output": 0 }
                        }
                    ],
                    "modelOverrides": {
                        "llama3.2": {
                            "reasoning": true
                        }
                    }
                }
            }
        }"#;
        std::fs::write(&models_path, json_content).unwrap();

        let registry = ModelRegistry::new_with_models_path(vec![], &models_path);
        let models = registry.get_models();

        assert!(
            models.len() >= 2,
            "Expected at least 2 models, got {}",
            models.len()
        );

        let llama = registry.find("ollama", "llama3.2");
        assert!(llama.is_some(), "llama3.2 should be found");
        let llama = llama.unwrap();
        assert_eq!(llama.base_url, "http://localhost:11434/v1");
        assert_eq!(llama.api, "openai-completions");
        assert!(
            llama.reasoning,
            "llama3.2 reasoning should be true (from modelOverrides)"
        );

        let ds = registry.find("ollama", "deepseek-r1:7b");
        assert!(ds.is_some(), "deepseek-r1:7b should be found");
        let ds = ds.unwrap();
        assert_eq!(ds.base_url, "http://localhost:11434/v1");
        assert!(ds.reasoning, "deepseek-r1:7b should have reasoning=true");

        let json_providers = registry
            .models_json_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ollama_config = json_providers.get("ollama");
        assert!(
            ollama_config.is_some(),
            "ollama provider config should be stored"
        );
        let ollama_config = ollama_config.unwrap();
        assert_eq!(
            ollama_config.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(ollama_config.api.as_deref(), Some("openai-completions"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_models_json_overrides_builtin() {
        let tmp_dir = std::env::temp_dir().join("pi-rs-test-models-override");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let models_path = tmp_dir.join("models.json");
        let json_content = r#"{
            "providers": {
                "openai": {
                    "baseUrl": "http://custom-proxy/v1",
                    "models": [
                        {
                            "id": "gpt-4o",
                            "contextWindow": 999999,
                            "maxTokens": 999999,
                            "cost": { "input": 0.5, "output": 1.5 }
                        }
                    ]
                }
            }
        }"#;
        std::fs::write(&models_path, json_content).unwrap();

        let builtin = vec![Model {
            input_limits: None,
            prompt_cache: None,
            provider: "openai".into(),
            api: "openai-completions".into(),
            id: "gpt-4o".into(),
            context_window: 128000,
            max_tokens: 16384,
            sampling_params: None,
            cost: pi_agent_core::pi_ai_types::ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
                tiers: vec![],
            },
            reasoning: false,
            name: "GPT-4o".into(),
            base_url: "https://api.openai.com".into(),
            thinking_level_map: None,
            input: vec!["text".to_string()],
            headers: None,
            compat: None,
        }];

        let registry = ModelRegistry::new_with_models_path(builtin, &models_path);
        let model = registry.find("openai", "gpt-4o");
        assert!(model.is_some());
        let model = model.unwrap();
        assert_eq!(model.context_window, 999999);
        assert_eq!(model.max_tokens, 999999);
        assert_eq!(model.cost.input, 0.5);
        assert_eq!(model.cost.output, 1.5);
        assert_eq!(model.base_url, "http://custom-proxy/v1");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_api_key_resolver_consulted_for_auth_and_key() {
        use std::sync::Arc;

        let mut registry = ModelRegistry::new(vec![]);
        // No env key, no models.json entry → no auth by default.
        assert!(!registry.has_configured_auth(&Model {
            input_limits: None,
            prompt_cache: None,
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: "test-provider-xyz".into(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".to_string()],
            cost: pi_agent_core::pi_ai_types::ModelCost {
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
        }));

        // Attach a resolver returning a stored key → auth + key resolution work.
        registry.set_api_key_resolver(Arc::new(|provider| {
            (provider == "test-provider-xyz").then(|| "sk-stored-123".to_string())
        }));
        assert!(registry.has_configured_auth(&Model {
            input_limits: None,
            prompt_cache: None,
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: "test-provider-xyz".into(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".to_string()],
            cost: pi_agent_core::pi_ai_types::ModelCost {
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
        }));
        assert_eq!(
            registry.get_api_key_for_provider("test-provider-xyz"),
            Some("sk-stored-123".to_string())
        );
        assert_eq!(registry.get_api_key_for_provider("anthropic"), None);
    }

    /// TS `resolveProviderAuth` precedence: stored credential beats ambient
    /// env, which is itself the last fallback. Kept in one test so the env
    /// mutation cannot race with itself.
    #[test]
    fn test_api_key_precedence_stored_before_env() {
        let mut registry = ModelRegistry::new(vec![]);
        std::env::set_var("BASETEN_API_KEY", "env-key");
        // No stored credential → env is used.
        assert_eq!(
            registry.get_api_key_for_provider("baseten").as_deref(),
            Some("env-key")
        );
        // Stored credential wins over env.
        registry.set_api_key_resolver(Arc::new(|provider| {
            (provider == "baseten").then(|| "stored-key".to_string())
        }));
        assert_eq!(
            registry.get_api_key_for_provider("baseten").as_deref(),
            Some("stored-key")
        );
        std::env::remove_var("BASETEN_API_KEY");
    }

    /// `wire_auth_resolver` makes stored `/login` credentials visible to auth
    /// checks and key resolution (regression: production session creation used
    /// to skip it, so `/model` never saw a just-logged-in provider).
    #[test]
    fn test_wire_auth_resolver_reads_auth_json() {
        let dir = std::env::temp_dir().join(format!("pi-auth-resolver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        std::fs::write(
            &path,
            r#"{"opencode-go":{"type":"api_key","key":"sk-test"}}"#,
        )
        .unwrap();
        let mut registry = ModelRegistry::new(vec![]);
        registry.wire_auth_resolver(path.clone());
        assert!(registry.is_provider_configured("opencode-go"));
        assert_eq!(
            registry.get_api_key_for_provider("opencode-go"),
            Some("sk-test".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TS `Models.checkAuth`: `ANTHROPIC_AUTH_TOKEN` counts as configured auth
    /// (the provider's `resolve` returns a Bearer credential for it), even
    /// though `get_env_api_key` deliberately skips it as a request key.
    #[test]
    fn test_configured_auth_counts_anthropic_auth_token() {
        let registry = ModelRegistry::new(vec![]);
        std::env::set_var("ANTHROPIC_AUTH_TOKEN", "bearer");
        let configured = registry.is_provider_configured("anthropic");
        let key = registry.get_api_key_for_provider("anthropic");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        assert!(
            configured,
            "ANTHROPIC_AUTH_TOKEN should count as configured auth"
        );
        assert!(
            key.is_none(),
            "ANTHROPIC_AUTH_TOKEN must not be returned as an API key"
        );
    }

    /// TS 0.84 `ModelsRefreshOptions`/`ModelsRefreshResult`: a cancelled
    /// signal short-circuits with `aborted: true`; missing models.json is
    /// surfaced as an error instead of being silently discarded.
    #[tokio::test]
    async fn test_refresh_shape_signal_and_errors() {
        let registry = ModelRegistry::new(vec![]);
        // Cancelled signal → aborted, no error.
        let (tx, rx) = tokio::sync::watch::channel(true);
        let result = registry
            .refresh(Some(&ModelsRefreshOptions {
                providers: None,
                signal: Some(rx),
            }))
            .await;
        assert!(result.aborted, "cancelled refresh must report aborted");
        assert!(result.errors.is_empty());
        drop(tx);

        // Missing models.json → error surfaced, not aborted.
        let missing = tempfile::tempdir().unwrap().path().join("nope.json");
        let registry2 = ModelRegistry::new_with_models_path(vec![], &missing);
        let result2 = registry2.refresh(None).await;
        assert!(!result2.aborted);
        assert!(
            result2.errors.contains_key("_models.json"),
            "missing models.json must be reported in errors: {:?}",
            result2.errors
        );
    }

    /// TS 0.84 `ProviderHeaders`: `null` header values in models.json are
    /// deletion markers — they never reach the wire, and an override `null`
    /// removes a previously set header (placeholder credentials cannot leak).
    #[test]
    fn test_apply_headers_with_deletions() {
        let mut target: HashMap<String, String> = HashMap::new();
        target.insert("authorization".into(), "Bearer placeholder".into());
        target.insert("x-api-key".into(), "sk-old".into());

        // Some → insert/overwrite; None → delete.
        let mut source: HashMap<String, Option<String>> = HashMap::new();
        source.insert("authorization".into(), None);
        source.insert("x-api-key".into(), Some("sk-new".into()));
        source.insert("x-custom".into(), Some("v".into()));
        apply_headers_with_deletions(&mut target, &source);

        assert!(
            !target.contains_key("authorization"),
            "null marker must delete the header"
        );
        assert_eq!(target.get("x-api-key").map(|s| s.as_str()), Some("sk-new"));
        assert_eq!(target.get("x-custom").map(|s| s.as_str()), Some("v"));
    }

    // ── Extension registerProvider (TS `applyExtension`) ───────────────

    fn extension_test_model(id: &str) -> Model {
        Model {
            input_limits: None,
            prompt_cache: None,
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "extp".to_string(),
            base_url: "https://orig.example.com".to_string(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".to_string()],
            cost: pi_agent_core::pi_ai_types::ModelCost::default(),
            context_window: 100_000,
            max_tokens: 4096,
            sampling_params: None,
            headers: None,
            compat: None,
        }
    }

    fn model_with(provider: &str, id: &str, api: &str, base_url: &str) -> Model {
        Model {
            provider: provider.to_string(),
            api: api.to_string(),
            base_url: base_url.to_string(),
            ..extension_test_model(id)
        }
    }

    /// Extension registrations may carry `models`; the old hook silently
    /// dropped them (serde had no `models` field). They replace every existing
    /// model of the provider and inherit provider-level api/baseUrl.
    #[test]
    fn test_register_provider_with_models_replaces_provider_models() {
        let registry = ModelRegistry::new_with_models_path(
            vec![extension_test_model("builtin-model")],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "name": "Extension Provider",
            "apiKey": "k",
            "api": "openai-completions",
            "baseUrl": "https://proxy.example.com",
            "models": [{
                "id": "custom-1",
                "name": "Custom 1",
                "reasoning": true,
                "input": ["text", "image"],
                "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
                "contextWindow": 200_000,
                "maxTokens": 4096
            }]
        }))
        .expect("models must deserialize");

        registry.register_provider("extp", config).unwrap();

        assert!(
            registry.find("extp", "builtin-model").is_none(),
            "extension models replace all existing provider models"
        );
        let model = registry.find("extp", "custom-1").expect("custom model");
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, "https://proxy.example.com");
        assert!(model.reasoning);
        assert_eq!(model.input, vec!["text".to_string(), "image".to_string()]);
        assert_eq!(model.context_window, 200_000);
    }

    /// `models.json` / `registerProvider` can carry `inputLimits` (#9631); it
    /// must reach the `Model` so image handling can honour the profile.
    #[test]
    fn test_register_provider_keeps_input_limits() {
        let registry = ModelRegistry::new_with_models_path(
            vec![],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "api": "openai-completions",
            "baseUrl": "https://proxy.example.com",
            "models": [{
                "id": "img-1",
                "name": "Img 1",
                "reasoning": false,
                "input": ["text", "image"],
                "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
                "contextWindow": 200_000,
                "maxTokens": 4096,
                "inputLimits": {
                    "maxRequestBytes": 1048576,
                    "images": {
                        "maxPerRequest": 12,
                        "resize": { "maxWidth": 512, "maxHeight": 512, "maxBytes": 1024, "jpegQuality": 70 }
                    }
                }
            }]
        }))
        .expect("models must deserialize");

        registry.register_provider("lim", config).unwrap();
        let model = registry.find("lim", "img-1").expect("model");
        let limits = model
            .input_limits
            .expect("inputLimits survives registration");
        assert_eq!(limits.max_request_bytes, Some(1_048_576));
        let images = limits.images.expect("images limits");
        assert_eq!(images.max_per_request, Some(12));
        let resize = images.resize.expect("resize profile");
        assert_eq!(resize.max_width, Some(512));
        assert_eq!(resize.jpeg_quality, Some(70));
    }

    /// Structurally invalid model definitions are rejected instead of
    /// registering a half-configured model (TS `applyExtension` throws).
    #[test]
    fn test_register_provider_models_require_api_and_base_url() {
        let registry = ModelRegistry::new_with_models_path(
            vec![],
            std::path::Path::new("/nonexistent/models.json"),
        );

        let missing_api: ProviderConfig = serde_json::from_value(serde_json::json!({
            "models": [{
                "id": "m",
                "name": "M",
                "reasoning": false,
                "input": ["text"],
                "cost": { "input": 0.0, "output": 0.0 },
                "contextWindow": 1000,
                "maxTokens": 100
            }]
        }))
        .unwrap();
        let error = registry
            .register_provider("extp", missing_api)
            .expect_err("missing api must fail");
        assert!(
            error.contains("no \"api\" specified"),
            "unexpected error: {error}"
        );

        let missing_base_url: ProviderConfig = serde_json::from_value(serde_json::json!({
            "api": "openai-completions",
            "models": [{
                "id": "m",
                "name": "M",
                "reasoning": false,
                "input": ["text"],
                "cost": { "input": 0.0, "output": 0.0 },
                "contextWindow": 1000,
                "maxTokens": 100
            }]
        }))
        .unwrap();
        let error = registry
            .register_provider("extp", missing_base_url)
            .expect_err("missing baseUrl must fail");
        assert!(
            error.contains("\"baseUrl\" is required"),
            "unexpected error: {error}"
        );

        // A rejected registration must not leave config behind.
        assert!(registry.get_provider_config("extp").is_none());
    }

    /// Unregistering restores the models the extension replaced
    /// (TS `unregisterProvider` recomposes the built-in layer).
    #[test]
    fn test_unregister_provider_restores_replaced_models() {
        let registry = ModelRegistry::new_with_models_path(
            vec![extension_test_model("builtin-model")],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "api": "openai-completions",
            "baseUrl": "https://proxy.example.com",
            "apiKey": "k",
            "models": [{
                "id": "custom-1",
                "name": "Custom 1",
                "reasoning": false,
                "input": ["text"],
                "cost": { "input": 0.0, "output": 0.0 },
                "contextWindow": 1000,
                "maxTokens": 100
            }]
        }))
        .unwrap();
        registry.register_provider("extp", config).unwrap();

        registry.unregister_provider("extp");

        assert!(registry.find("extp", "custom-1").is_none());
        assert!(registry.find("extp", "builtin-model").is_some());
        assert!(registry.get_provider_config("extp").is_none());
    }

    /// Without `models`, a provider-level `baseUrl` overrides the existing
    /// provider models (documented TS `registerProvider` use case).
    #[test]
    fn test_register_provider_base_url_overrides_existing_models() {
        let registry = ModelRegistry::new_with_models_path(
            vec![extension_test_model("builtin-model")],
            std::path::Path::new("/nonexistent/models.json"),
        );
        registry
            .register_provider(
                "extp",
                ProviderConfig {
                    base_url: Some("https://proxy.example.com".to_string()),
                    api_key: Some("k".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let model = registry.find("extp", "builtin-model").expect("model");
        assert_eq!(model.base_url, "https://proxy.example.com");
        assert!(
            registry.find("extp", "builtin-model").is_some(),
            "baseUrl-only registration keeps existing models"
        );
    }

    /// A registration without `models`/`baseUrl` only records auth config and
    /// leaves the model list untouched (e.g. the `--api-key` path).
    #[test]
    fn test_register_provider_without_models_keeps_existing_models() {
        let registry = ModelRegistry::new_with_models_path(
            vec![extension_test_model("builtin-model")],
            std::path::Path::new("/nonexistent/models.json"),
        );
        registry
            .register_provider(
                "extp",
                ProviderConfig {
                    api_key: Some("k".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let model = registry.find("extp", "builtin-model").expect("model");
        assert_eq!(model.base_url, "https://orig.example.com");
        assert!(registry.has_configured_auth(&model));
    }

    /// Re-registering merges defined values over the previous registration and
    /// keeps previously defined fields (TS `ModelRuntime.registerProvider`).
    #[test]
    fn test_register_provider_merges_with_previous_registration() {
        let registry = ModelRegistry::new_with_models_path(
            vec![],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let with_models: ProviderConfig = serde_json::from_value(serde_json::json!({
            "baseUrl": "https://a.example.com",
            "apiKey": "k1",
            "api": "openai-completions",
            "models": [{
                "id": "m",
                "name": "M",
                "reasoning": false,
                "input": ["text"],
                "cost": { "input": 0.0, "output": 0.0 },
                "contextWindow": 1000,
                "maxTokens": 100
            }]
        }))
        .unwrap();
        registry.register_provider("extp", with_models).unwrap();

        // Second registration only updates the key: baseUrl/api/models survive.
        registry
            .register_provider(
                "extp",
                ProviderConfig {
                    api_key: Some("k2".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let config = registry.get_provider_config("extp").expect("config");
        assert_eq!(config.base_url.as_deref(), Some("https://a.example.com"));
        assert_eq!(config.api.as_deref(), Some("openai-completions"));
        assert_eq!(config.api_key.as_deref(), Some("k2"));
        assert_eq!(config.models.as_ref().map(Vec::len), Some(1));
        assert!(registry.find("extp", "m").is_some());
    }

    /// A `baseUrl`-only registration rewrites the existing models in place, and
    /// unregistering restores the original base URL (TS `recomposeProvider`
    /// rebuilds from the built-in layer). Regression: only model-bearing
    /// registrations were snapshotted, so the rewrite leaked past unregister.
    #[test]
    fn test_unregister_provider_restores_base_url_override() {
        let registry = ModelRegistry::new_with_models_path(
            vec![extension_test_model("builtin-model")],
            std::path::Path::new("/nonexistent/models.json"),
        );
        registry
            .register_provider(
                "extp",
                ProviderConfig {
                    base_url: Some("https://proxy.example.com".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.find("extp", "builtin-model").map(|m| m.base_url),
            Some("https://proxy.example.com".to_string())
        );

        registry.unregister_provider("extp");

        assert_eq!(
            registry.find("extp", "builtin-model").map(|m| m.base_url),
            Some("https://orig.example.com".to_string()),
            "unregister must restore the pre-registration base URL"
        );
        assert!(registry.get_provider_config("extp").is_none());
    }

    /// `api`/`baseUrl` fall back to the layer being replaced via
    /// `findModelDefaults` (same id → same api → first openai-completions →
    /// first model), matching TS `applyExtension`.
    #[test]
    fn test_register_provider_models_use_find_model_defaults_chain() {
        let registry = ModelRegistry::new_with_models_path(
            vec![
                model_with(
                    "extp",
                    "openai-ish",
                    "openai-completions",
                    "https://oa.example.com",
                ),
                model_with(
                    "extp",
                    "anthropic-ish",
                    "anthropic-messages",
                    "https://an.example.com",
                ),
            ],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "models": [
                {
                    "id": "by-api",
                    "name": "By Api",
                    "api": "anthropic-messages",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": { "input": 0.0, "output": 0.0 },
                    "contextWindow": 1000,
                    "maxTokens": 100
                },
                {
                    "id": "by-openai",
                    "name": "By OpenAI",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": { "input": 0.0, "output": 0.0 },
                    "contextWindow": 1000,
                    "maxTokens": 100
                }
            ]
        }))
        .unwrap();

        registry.register_provider("extp", config).unwrap();

        // Explicit api selects the first model with that api; baseUrl follows.
        let by_api = registry.find("extp", "by-api").expect("by-api");
        assert_eq!(by_api.api, "anthropic-messages");
        assert_eq!(by_api.base_url, "https://an.example.com");

        // No api hint: prefer the first openai-completions model.
        let by_openai = registry.find("extp", "by-openai").expect("by-openai");
        assert_eq!(by_openai.api, "openai-completions");
        assert_eq!(by_openai.base_url, "https://oa.example.com");
    }

    /// `samplingParams` on extension model definitions is preserved (TS spreads
    /// the definition into the model). Previously it was silently dropped.
    #[test]
    fn test_register_provider_models_keep_sampling_params() {
        let registry = ModelRegistry::new_with_models_path(
            vec![],
            std::path::Path::new("/nonexistent/models.json"),
        );
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "api": "openai-completions",
            "baseUrl": "https://proxy.example.com",
            "models": [{
                "id": "m",
                "name": "M",
                "reasoning": false,
                "input": ["text"],
                "cost": { "input": 0.0, "output": 0.0 },
                "contextWindow": 1000,
                "maxTokens": 100,
                "samplingParams": { "temperature": 0.25 }
            }]
        }))
        .unwrap();

        registry.register_provider("extp", config).unwrap();

        let model = registry.find("extp", "m").expect("model");
        let sampling = model.sampling_params.expect("sampling_params");
        assert_eq!(
            sampling
                .get("temperature")
                .and_then(serde_json::Value::as_f64),
            Some(0.25)
        );
    }
}
