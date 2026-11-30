//! pi-web-search — `web_search` / `web_fetch` 工具扩展。
//!
//! 支持三个后端：
//! - **DeepSeek Search/Fetch API**（`POST /v1/tools/search` /
//!   `/v1/tools/fetch`，Bearer 鉴权；请求/响应/错误码见
//!   <https://api-docs.deepseek.com/zh-cn/api/search> 与 `/api/fetch`）；
//! - **SearXNG**（`GET {baseUrl}/search?format=json`；实例必须在
//!   `search.formats` 里启用 `json`，否则一律 403）。SearXNG 只有搜索 API，
//!   没有 Fetch API，该后端下 `web_fetch` 会返回可执行提示；
//! - **本地 Ollama 实验性 API**（原 `@ollama/pi-web-search` 行为）。
//!
//! 后端可配置（settings.json `webSearch`，见 [`WebSearchConfig`]），每一档
//! 的优先级都是「settings → 环境变量 → 内置默认」：
//!
//! | 配置项 | 环境变量 | 默认 |
//! | ------ | -------- | ---- |
//! | `webSearch.provider` | `PI_WEB_SEARCH_PROVIDER` | `auto`（配了 SearXNG 实例用 SearXNG，否则有 DeepSeek 凭据用 DeepSeek，否则 Ollama） |
//! | `webSearch.deepseek.apiKey` | `DEEPSEEK_API_KEY` | 无（缺凭据时 `auto` 不选 DeepSeek） |
//! | `webSearch.deepseek.baseUrl` | `DEEPSEEK_BASE_URL` | `https://api.deepseek.com` |
//! | `webSearch.searxng.baseUrl` | `SEARXNG_BASE_URL` / `SEARXNG_URL` | 无（缺地址时 `auto` 不选 SearXNG） |
//! | `webSearch.searxng.apiKey` | `SEARXNG_API_KEY` | 无（实例前面有网关鉴权时才用） |
//! | `webSearch.searxng.language` / `.categories` / `.safeSearch` | — | 实例默认 |
//! | `webSearch.ollama.host` | `OLLAMA_HOST` / `OLLAMA_BASE_URL` | `http://localhost:11434` |
//!
//! # 搜索与抓取分开配置
//!
//! `web_search` 和 `web_fetch` 各自选后端，互不影响：
//!
//! | 工具 | 配置段 | `provider` 取值 |
//! | ---- | ------ | --------------- |
//! | `web_search` | `webSearch` | `auto`（默认）/ `searxng` / `deepseek` / `ollama` |
//! | `web_fetch` | `webFetch` | `auto`（默认）/ `crawl4ai` / `deepseek` / `ollama` |
//!
//! `webFetch.provider = "auto"` 时：配了 Crawl4AI 实例就用它；否则用搜索后端
//! 自带的 Fetch API（deepseek / ollama）；搜索后端是 SearXNG 时回退到 DeepSeek
//! 凭据；连凭据都没有才返回可执行提示。因此 `provider: "deepseek"` / `"ollama"`
//! 的用户**不用写 `webFetch` 段**，`web_fetch` 直接走它们自带的 `/fetch` 端点。
//! DeepSeek / Ollama 的凭据共用 `webSearch.deepseek` / `webSearch.ollama`
//! （同一个 key 没必要配两遍）。
//!
//! Crawl4AI 是一个 `POST {baseUrl}/md` 的「URL → 干净正文 Markdown」实例
//! （`f` 四档 `fit` / `raw` / `bm25` / `llm`，见 [`Crawl4aiConfig`]）：
//!
//! | 配置项 | 环境变量 | 默认 |
//! | ------ | -------- | ---- |
//! | `webFetch.provider` | `PI_WEB_FETCH_PROVIDER` | `auto`（配了 Crawl4AI 就用它） |
//! | `webFetch.crawl4ai.baseUrl` | `CRAWL4AI_BASE_URL` | 无 |
//! | `webFetch.crawl4ai.apiKey` | `CRAWL4AI_TOKEN` / `CRAWL4AI_API_KEY` | 无（作为 `Authorization: Bearer` 发送） |
//! | `webFetch.crawl4ai.filter` / `.query` | — | `fit` / 无（`bm25` 必须配 `query`） |
//!
//! 宿主（`create_agent_session`）还会把 `ModelRuntime` 解析到的 DeepSeek
//! 凭据（auth.json / models.json / 环境变量）填进 `apiKey`，因此
//! `pi /login deepseek` 之后无需再设环境变量。
//!
//! Ollama 路径的工具名、参数 schema、输出文本与 `details`、错误文本保持
//! 与原版一致（`max_results` 默认 5；401 → "Unauthorized. Run
//! `ollama signin`…"）。DeepSeek / SearXNG 复用同一套工具契约（同样的
//! 输出格式与 `details` 结构），差异见 `DEVIATIONS.md`。
use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use pi_extension_api::{
    ExtensionContext, HookHandler, ToolCallOutput, ToolDefinition, ToolRegistry,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::timeout;

/// 默认 Ollama 地址，与原版 `getOllamaHost()` 一致。
const DEFAULT_OLLAMA_HOST: &str = "http://localhost:11434";
/// DeepSeek API Base URL（Search/Fetch 端点由它派生出 `/v1/tools/...`）。
const DEFAULT_DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";
/// 单次请求超时（原版无显式超时，依赖调用方 signal）。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 原版工具默认返回条数。
const DEFAULT_MAX_RESULTS: u64 = 5;
/// `web_fetch` 的 `details.links` 最多保留的条数（Crawl4AI `/crawl` 会返回
/// 上百条内链，全塞给模型没有意义）。
const MAX_LINKS: usize = 200;
/// 单次搜索返回条数的上限：既是 DeepSeek Search API 的 `count` 上限，也是
/// SearXNG 路径客户端截断的上限（超过 50 条对模型没有额外价值）。
const MAX_RESULT_COUNT: u64 = 50;
/// DeepSeek Search API 的 `query` 上限（Unicode 字符数）。
const DEEPSEEK_MAX_QUERY_CHARS: usize = 128;

const PROVIDER_ENV: &str = "PI_WEB_SEARCH_PROVIDER";
const DEEPSEEK_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";
const DEEPSEEK_BASE_URL_ENV: &str = "DEEPSEEK_BASE_URL";
const SEARXNG_BASE_URL_ENV: &str = "SEARXNG_BASE_URL";
/// 其他 SearXNG 工具（MCP server / 脚本）常用的地址变量，作为
/// `SEARXNG_BASE_URL` 的兜底。
const SEARXNG_URL_ENV: &str = "SEARXNG_URL";
const SEARXNG_API_KEY_ENV: &str = "SEARXNG_API_KEY";
const FETCH_PROVIDER_ENV: &str = "PI_WEB_FETCH_PROVIDER";
const CRAWL4AI_BASE_URL_ENV: &str = "CRAWL4AI_BASE_URL";
const CRAWL4AI_TOKEN_ENV: &str = "CRAWL4AI_TOKEN";
/// 同上；有的部署习惯用 `*_API_KEY` 命名。
const CRAWL4AI_API_KEY_ENV: &str = "CRAWL4AI_API_KEY";
/// `auto` 也找不到可抓取的后端时的提示（搜索走 SearXNG，且没有 DeepSeek 凭据）。
const NO_FETCH_BACKEND: &str = "web_fetch has no backend available: the SearXNG search backend \
    only exposes a search API, and no DeepSeek credentials were found as a fallback. Configure \
    webFetch.provider ('crawl4ai' with webFetch.crawl4ai.baseUrl, 'deepseek', or 'ollama').";

// ============================================================================
// API 响应类型
// ============================================================================

/// 搜索结果的公共字段。DeepSeek 额外提供 `summary` / `snippet`，Ollama 只有
/// `content`；`body()` 负责选出最适合给模型阅读的一段。
#[derive(Debug, Clone, Deserialize)]
struct SearchResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    snippet: String,
}

impl SearchResult {
    /// DeepSeek 的 `summary`（约 600～800 字）面向模型阅读，优先使用；
    /// 缺失时依次回退到短摘要 `snippet` 和 `content`。
    fn body(&self) -> &str {
        let summary = self.summary.trim();
        if !summary.is_empty() {
            return summary;
        }
        let snippet = self.snippet.trim();
        if !snippet.is_empty() {
            return snippet;
        }
        self.content.trim()
    }
}

/// `web_fetch` 的响应：Ollama 原样返回，DeepSeek Fetch 不返回 `links`
/// （反序列化为空数组）。
#[derive(Debug, Clone, Deserialize)]
struct FetchResponse {
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    links: Vec<String>,
}

// ============================================================================
// 配置（settings.json `webSearch`）
// ============================================================================

/// `web_search` 后端配置，对应 settings.json 的 `webSearch` 段
/// （pi-rs 扩展；TS 原版无对应设置，只有本地 Ollama）。
///
/// ```json
/// {
///   "webSearch": {
///     "provider": "auto",
///     "deepseek": { "baseUrl": "https://api.deepseek.com", "apiKey": "${DEEPSEEK_API_KEY}" },
///     "searxng": { "baseUrl": "http://localhost:8080", "language": "zh-CN" },
///     "ollama": { "host": "http://localhost:11434" }
///   }
/// }
/// ```
///
/// 每一档的优先级都是「settings → 环境变量 → 内置默认」，因此只用环境变量
/// 的既有用法不受影响。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct WebSearchConfig {
    /// `"auto"`（默认）/ `"searxng"` / `"deepseek"` / `"ollama"`。`auto` 依次
    /// 尝试：配了 SearXNG 实例地址 → SearXNG；有 DeepSeek 凭据 → DeepSeek；
    /// 否则 Ollama。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek: Option<DeepSeekConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searxng: Option<SearxngConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ollama: Option<OllamaConfig>,
}

/// DeepSeek Search/Fetch 后端设置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeepSeekConfig {
    /// 覆盖 API base URL；接受 `https://api.deepseek.com` 或带 `/v1` 的写法。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// API Key；支持 `${ENV}` 模板（由宿主解析后传入）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

/// 本地 Ollama 后端设置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct OllamaConfig {
    /// Ollama 地址，默认 `http://localhost:11434`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// 自建 [SearXNG](https://docs.searxng.org/) 实例设置。
///
/// 实例必须在 `settings.yml` 的 `search.formats` 里启用 `json`
/// （SearXNG 默认只有 `html`），否则 `/search?format=json` 一律返回 403。
/// `language` / `categories` / `safeSearch` 不配则用实例默认值。
///
/// ```json
/// {
///   "webSearch": {
///     "provider": "searxng",
///     "searxng": {
///       "baseUrl": "http://localhost:8080",
///       "apiKey": "${SEARXNG_API_KEY}",
///       "language": "zh-CN",
///       "categories": "general,it",
///       "safeSearch": 1
///     }
///   }
/// }
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SearxngConfig {
    /// 实例根地址（如 `http://localhost:8080`；粘贴 `.../search` 端点也能识别）；
    /// 缺省回落到 `SEARXNG_BASE_URL` / `SEARXNG_URL`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// SearXNG 本身没有 API Key；这一项用于实例前面有反向代理/网关鉴权的
    /// 情况，作为 `Authorization: Bearer <key>` 发送。支持 `${ENV}` 模板。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// `language` 参数（如 `zh-CN`、`all`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// `categories` 参数，逗号分隔（如 `general,it`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub categories: Option<String>,
    /// `safesearch` 参数：0 关 / 1 中等 / 2 严格。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safe_search: Option<u8>,
}

/// `web_fetch` 后端配置，对应 settings.json 的 `webFetch` 段。
///
/// 与 `webSearch` 完全独立：搜索可以走 SearXNG，抓取走 Crawl4AI 实例。DeepSeek
/// / Ollama 的凭据仍共用 `webSearch.deepseek` / `webSearch.ollama`（同一个 key
/// 没必要配两遍）。
///
/// ```json
/// {
///   "webSearch": {
///     "provider": "searxng",
///     "searxng": { "baseUrl": "http://localhost:8080" }
///   },
///   "webFetch": {
///     "provider": "crawl4ai",
///     "crawl4ai": {
///       "baseUrl": "http://localhost:11235",
///       "apiKey": "${CRAWL4AI_TOKEN}",
///       "filter": "fit"
///     }
///   }
/// }
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct WebFetchConfig {
    /// `"auto"`（默认）/ `"crawl4ai"` / `"deepseek"` / `"ollama"`。`auto` 依次
    /// 尝试：配了 Crawl4AI 实例 → Crawl4AI；搜索后端自带 Fetch API（deepseek /
    /// ollama）→ 用它；搜索是 SearXNG 时有 DeepSeek 凭据 → 用 DeepSeek 抓取；
    /// 都没有才返回可执行提示。所以 `deepseek` / `ollama` 用户不用配这一段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crawl4ai: Option<Crawl4aiConfig>,
}

/// [Crawl4AI](https://github.com/unclecode/crawl4ai) 实例设置：`POST {baseUrl}/md`
/// 把 URL 变成干净正文 Markdown。
///
/// 两种调用方式（`endpoint`）：
/// - `md`（默认）：`POST {baseUrl}/md`，body `{url, f[, q]}`，只返回正文
///   Markdown；`f` 四档 `fit` / `raw` / `bm25` / `llm`（`bm25` 要配 `query`）。
/// - `crawl`：`POST {baseUrl}/crawl`，body `{urls: [url]}`，返回 Crawl4AI 的
///   完整 JSON——正文 Markdown + `metadata.title` + `links`（internal /
///   external），因此 `Title` 与 `Links found` 都是真实值；代价是不做内容
///   过滤（`filter` / `query` 只对 `md` 生效）。
///
/// ```json
/// { "baseUrl": "http://localhost:11235", "apiKey": "${CRAWL4AI_TOKEN}",
///   "endpoint": "md", "filter": "bm25", "query": "价格 参数" }
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Crawl4aiConfig {
    /// 实例地址（如 `http://localhost:11235`；粘贴 `.../md` 端点也能识别）；
    /// 缺省回落到 `CRAWL4AI_BASE_URL`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Bearer 凭据（`Authorization: Bearer <token>`）；支持 `${ENV}` 模板，
    /// 缺省回落到 `CRAWL4AI_TOKEN` / `CRAWL4AI_API_KEY`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// 调用的端点：`md`（默认，`POST {baseUrl}/md`，返回正文 Markdown，支持
    /// `filter` 四档）/ `crawl`（`POST {baseUrl}/crawl`，返回 Crawl4AI 的完整
    /// JSON：正文 Markdown + `metadata.title` + `links`，但不过滤）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// 抽取档位（`/md` 请求里的 `f`）：`fit`（默认）/ `raw` / `bm25` / `llm`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// `bm25` 档的关键词（请求里的 `q`，如 `"价格 参数"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

// ============================================================================
// 后端选择
// ============================================================================

#[derive(Debug, Clone)]
enum Backend {
    Ollama {
        host: String,
    },
    DeepSeek {
        base_url: String,
        api_key: String,
    },
    SearXng {
        base_url: String,
        /// 反向代理/网关鉴权用；SearXNG 本身不校验。
        api_key: Option<String>,
        language: Option<String>,
        categories: Option<String>,
        safe_search: Option<u8>,
    },
    /// 配置无效（未知 provider、显式 DeepSeek 但缺 key、显式 SearXNG 但缺
    /// 实例地址）。保留错误信息，在工具调用时返回，而不是静默回退到另一个
    /// 后端。
    Invalid {
        message: String,
    },
}

/// `web_fetch` 的后端（与搜索后端独立解析）。
#[derive(Debug, Clone)]
enum FetchTarget {
    /// Crawl4AI `/md`：URL → 干净正文 Markdown。
    Crawl4ai(Crawl4aiService),
    /// 后端自带的 Fetch API（DeepSeek `/v1/tools/fetch`、Ollama
    /// `/api/experimental/web_fetch`）。
    Api(Backend),
    /// 配置无效（显式选了某个后端但缺地址/凭据、档位拼错、`bm25` 缺 `query`）。
    /// 保留错误信息，在工具调用时返回，不静默回落到另一个后端。
    Invalid { message: String },
}

/// 解析好的 Crawl4AI 实例配置。
#[derive(Debug, Clone)]
struct Crawl4aiService {
    /// 实例根地址（`endpoint` / `prefix` 按它拼端点）。
    base_url: String,
    api_key: Option<String>,
    /// `md`（默认）或 `crawl`。
    endpoint: Crawl4aiEndpoint,
    filter: Crawl4aiFilter,
    query: Option<String>,
}

impl Crawl4aiService {
    /// 实际请求的 URL。
    fn url(&self) -> String {
        match self.endpoint {
            Crawl4aiEndpoint::Md => format!("{}/md", self.base_url),
            Crawl4aiEndpoint::Crawl => format!("{}/crawl", self.base_url),
        }
    }
}

impl Crawl4aiService {
    fn new(sources: &Crawl4aiSources) -> Result<Self, String> {
        let base_url = sources
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .ok_or_else(|| {
                format!(
                    "Crawl4AI instance URL is empty. Set webFetch.crawl4ai.baseUrl or \
                     {CRAWL4AI_BASE_URL_ENV}."
                )
            })?;
        let base_url = base_url.trim_end_matches('/');
        // 允许直接粘贴端点（`http://host:11235/md`）
        let base_url = base_url
            .strip_suffix("/md")
            .unwrap_or(base_url)
            .trim_end_matches('/');
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(format!(
                "webFetch.crawl4ai.baseUrl must be an http(s) URL (got '{base_url}'), \
                 e.g. http://localhost:11235."
            ));
        }
        let filter = Crawl4aiFilter::parse(sources.filter.as_deref())?;
        let query = non_empty(sources.query.clone());
        if filter == Crawl4aiFilter::Bm25 && query.is_none() {
            return Err(
                "webFetch.crawl4ai.query is required when webFetch.crawl4ai.filter is 'bm25' \
                 (the keywords used to cut a long page)."
                    .to_string(),
            );
        }
        let endpoint = Crawl4aiEndpoint::parse(sources.endpoint.as_deref())?;
        Ok(Self {
            base_url: base_url.to_string(),
            api_key: non_empty(sources.api_key.clone()),
            endpoint,
            filter,
            query,
        })
    }
}

/// Crawl4AI 端点：`/md`（正文 Markdown）或 `/crawl`（完整 JSON：正文 +
/// `metadata.title` + `links`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crawl4aiEndpoint {
    Md,
    Crawl,
}

impl Crawl4aiEndpoint {
    fn parse(value: Option<&str>) -> Result<Self, String> {
        let endpoint = value.map(|value| value.trim().to_ascii_lowercase());
        match endpoint.as_deref() {
            None | Some("") | Some("md") => Ok(Self::Md),
            Some("crawl") => Ok(Self::Crawl),
            Some(other) => Err(format!(
                "webFetch.crawl4ai.endpoint must be 'md' or 'crawl' (got '{other}')."
            )),
        }
    }
}

/// Crawl4AI `/md` 的 `f` 档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crawl4aiFilter {
    /// 正文（默认）
    Fit,
    /// 整页 DOM
    Raw,
    /// 按 `q` 关键词相关度截取（长文）
    Bm25,
    /// 实例配好 LLM key 时可用
    Llm,
}

impl Crawl4aiFilter {
    fn parse(value: Option<&str>) -> Result<Self, String> {
        let filter = value.map(|value| value.trim().to_ascii_lowercase());
        match filter.as_deref() {
            None | Some("") | Some("fit") => Ok(Self::Fit),
            Some("raw") => Ok(Self::Raw),
            Some("bm25") => Ok(Self::Bm25),
            Some("llm") => Ok(Self::Llm),
            Some(other) => Err(format!(
                "webFetch.crawl4ai.filter must be one of 'fit', 'raw', 'bm25', 'llm' \
                 (got '{other}')."
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Fit => "fit",
            Self::Raw => "raw",
            Self::Bm25 => "bm25",
            Self::Llm => "llm",
        }
    }
}

/// SearXNG 后端的配置来源（settings 段 + 环境变量）。
#[derive(Debug, Clone, Default)]
struct SearxngSources {
    base_url: Option<String>,
    api_key: Option<String>,
    language: Option<String>,
    categories: Option<String>,
    safe_search: Option<u8>,
}

/// Crawl4AI 实例的配置来源（settings 段 + 环境变量）。
#[derive(Debug, Clone, Default)]
struct Crawl4aiSources {
    base_url: Option<String>,
    api_key: Option<String>,
    endpoint: Option<String>,
    filter: Option<String>,
    query: Option<String>,
}

/// `web_fetch` 的配置来源：settings 的 `webFetch` 段 → 环境变量。
#[derive(Debug, Clone, Default)]
struct FetchSources {
    provider: Option<String>,
    crawl4ai: Crawl4aiSources,
}

impl FetchSources {
    fn from_config(config: &WebFetchConfig) -> Self {
        let crawl4ai = config.crawl4ai.clone().unwrap_or_default();
        Self {
            provider: non_empty(config.provider.clone())
                .or_else(|| env_non_empty(FETCH_PROVIDER_ENV)),
            crawl4ai: Crawl4aiSources {
                base_url: non_empty(crawl4ai.base_url)
                    .or_else(|| env_non_empty(CRAWL4AI_BASE_URL_ENV)),
                api_key: non_empty(crawl4ai.api_key)
                    .or_else(|| env_non_empty(CRAWL4AI_TOKEN_ENV))
                    .or_else(|| env_non_empty(CRAWL4AI_API_KEY_ENV)),
                endpoint: non_empty(crawl4ai.endpoint),
                filter: non_empty(crawl4ai.filter),
                query: non_empty(crawl4ai.query),
            },
        }
    }

    fn crawl4ai_configured(&self) -> bool {
        self.crawl4ai.base_url.is_some()
    }
}

/// 后端配置来源：settings 的 `webSearch` 段 → 环境变量 → 内置默认。
#[derive(Debug, Clone, Default)]
struct BackendSources {
    provider: Option<String>,
    deepseek_api_key: Option<String>,
    deepseek_base_url: Option<String>,
    ollama_host: Option<String>,
    searxng: SearxngSources,
}

impl BackendSources {
    /// 合并 settings 与进程环境（settings 优先）。
    fn from_config(config: &WebSearchConfig) -> Self {
        let deepseek = config.deepseek.clone().unwrap_or_default();
        let searxng = config.searxng.clone().unwrap_or_default();
        let ollama = config.ollama.clone().unwrap_or_default();
        Self {
            provider: non_empty(config.provider.clone()).or_else(|| env_non_empty(PROVIDER_ENV)),
            deepseek_api_key: non_empty(deepseek.api_key)
                .or_else(|| env_non_empty(DEEPSEEK_API_KEY_ENV)),
            deepseek_base_url: non_empty(deepseek.base_url)
                .or_else(|| env_non_empty(DEEPSEEK_BASE_URL_ENV)),
            ollama_host: non_empty(ollama.host)
                .or_else(|| env_non_empty("OLLAMA_HOST"))
                .or_else(|| env_non_empty("OLLAMA_BASE_URL")),
            searxng: SearxngSources {
                base_url: non_empty(searxng.base_url)
                    .or_else(|| env_non_empty(SEARXNG_BASE_URL_ENV))
                    .or_else(|| env_non_empty(SEARXNG_URL_ENV)),
                api_key: non_empty(searxng.api_key).or_else(|| env_non_empty(SEARXNG_API_KEY_ENV)),
                language: non_empty(searxng.language),
                categories: non_empty(searxng.categories),
                safe_search: searxng.safe_search,
            },
        }
    }

    /// `web_fetch` 的后端：由 `webFetch` 段独立选择，DeepSeek / Ollama 的凭据
    /// 复用 `webSearch` 里的。
    ///
    /// `search` 是已经解析好的搜索后端，`auto` 时用它判断"搜索后端本身有没有
    /// Fetch API"。
    fn resolve_fetch(&self, fetch: &FetchSources, search: &Backend) -> FetchTarget {
        let source = if fetch.provider.is_some() {
            format!("{FETCH_PROVIDER_ENV}/webFetch.provider")
        } else {
            "webFetch.provider".to_string()
        };
        let mode = fetch
            .provider
            .as_deref()
            .map(str::trim)
            .unwrap_or("auto")
            .to_ascii_lowercase();
        let crawl4ai = || match Crawl4aiService::new(&fetch.crawl4ai) {
            Ok(service) => FetchTarget::Crawl4ai(service),
            Err(message) => FetchTarget::Invalid { message },
        };
        match mode.as_str() {
            // `auto`（都不配 `webFetch` 时的默认）：Crawl4AI 实例 → 搜索后端自带的
            // Fetch API → DeepSeek 凭据 → 明确报错。搜索走 SearXNG 时没有第 2 步，
            // 但只要有 DeepSeek 凭据就自动用它抓取，不需要额外写 `webFetch`。
            "" | "auto" => {
                if fetch.crawl4ai_configured() {
                    crawl4ai()
                } else if matches!(search, Backend::DeepSeek { .. } | Backend::Ollama { .. }) {
                    FetchTarget::Api(search.clone())
                } else if let Some(key) = non_empty(self.deepseek_api_key.clone()) {
                    FetchTarget::Api(Backend::deepseek(self.deepseek_base_url.as_deref(), &key))
                } else {
                    FetchTarget::Invalid {
                        message: NO_FETCH_BACKEND.to_string(),
                    }
                }
            }
            "crawl4ai" => match fetch.crawl4ai_configured() {
                true => crawl4ai(),
                false => FetchTarget::Invalid {
                    message: format!(
                        "Crawl4AI backend selected ({source}) but no instance URL is configured. \
                         Set webFetch.crawl4ai.baseUrl or {CRAWL4AI_BASE_URL_ENV} \
                         (e.g. http://localhost:11235)."
                    ),
                },
            },
            "deepseek" => match non_empty(self.deepseek_api_key.clone()) {
                Some(key) => {
                    FetchTarget::Api(Backend::deepseek(self.deepseek_base_url.as_deref(), &key))
                }
                None => FetchTarget::Invalid {
                    message: format!(
                        "DeepSeek fetch backend selected ({source}) but no API key is configured. \
                         Set webSearch.deepseek.apiKey, {DEEPSEEK_API_KEY_ENV}, or log in with \
                         `pi /login deepseek`."
                    ),
                },
            },
            "ollama" => FetchTarget::Api(Backend::ollama(self.ollama_host.as_deref())),
            other => FetchTarget::Invalid {
                message: format!(
                    "Unknown web fetch provider '{other}' (from {source}). Use 'auto', \
                     'crawl4ai', 'deepseek', or 'ollama'."
                ),
            },
        }
    }

    fn resolve(&self) -> Backend {
        let source = if self.provider.is_some() {
            format!("{PROVIDER_ENV}/webSearch.provider")
        } else {
            "webSearch.provider".to_string()
        };
        let mode = self
            .provider
            .as_deref()
            .map(str::trim)
            .unwrap_or("auto")
            .to_ascii_lowercase();
        let api_key = non_empty(self.deepseek_api_key.clone());
        let base_url = self.deepseek_base_url.as_deref();
        let ollama_host = self.ollama_host.as_deref();
        let searxng_configured = self.searxng.base_url.is_some();
        match mode.as_str() {
            // `auto`：SearXNG 是显式配置的实例地址，比"碰巧存在"的 DeepSeek
            // 凭据更明确，排在最前；都没有才回落到本地 Ollama。
            "" | "auto" => {
                if searxng_configured {
                    Backend::searxng(&self.searxng)
                } else {
                    match api_key {
                        Some(key) => Backend::deepseek(base_url, &key),
                        None => Backend::ollama(ollama_host),
                    }
                }
            }
            "searxng" => match searxng_configured {
                true => Backend::searxng(&self.searxng),
                false => Backend::Invalid {
                    message: format!(
                        "SearXNG backend selected ({source}) but no instance URL is configured. \
                         Set webSearch.searxng.baseUrl, {SEARXNG_BASE_URL_ENV}, or {SEARXNG_URL_ENV} \
                         (e.g. http://localhost:8080)."
                    ),
                },
            },
            "deepseek" => match api_key {
                Some(key) => Backend::deepseek(base_url, &key),
                None => Backend::Invalid {
                    message: format!(
                        "DeepSeek backend selected ({source}) but no API key is configured. \
                         Set webSearch.deepseek.apiKey, {DEEPSEEK_API_KEY_ENV}, or log in with \
                         `pi /login deepseek`."
                    ),
                },
            },
            "ollama" => Backend::ollama(ollama_host),
            other => Backend::Invalid {
                message: format!(
                    "Unknown web search provider '{other}' (from {source}). Use 'auto', \
                     'searxng', 'deepseek', or 'ollama'."
                ),
            },
        }
    }
}

impl Backend {
    fn ollama(host: Option<&str>) -> Self {
        let host = host
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .unwrap_or(DEFAULT_OLLAMA_HOST)
            .trim_end_matches('/');
        Self::Ollama {
            host: host.to_string(),
        }
    }

    fn deepseek(base_url: Option<&str>, api_key: &str) -> Self {
        let api_key = api_key.trim();
        if api_key.is_empty() {
            return Self::Invalid {
                message: format!(
                    "DeepSeek API key is empty. Set {DEEPSEEK_API_KEY_ENV} or configure \
                     DeepSeek auth in pi-rs."
                ),
            };
        }
        let base_url = base_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_DEEPSEEK_BASE_URL)
            .trim_end_matches('/');
        // 同时接受 `https://api.deepseek.com` 与 OpenAI 兼容的
        // `https://api.deepseek.com/v1` 两种写法。
        let base_url = base_url
            .strip_suffix("/v1")
            .unwrap_or(base_url)
            .trim_end_matches('/');
        Self::DeepSeek {
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
        }
    }

    /// 解析 SearXNG 实例地址：接受 `.../`、`.../search` 两种写法，只允许
    /// http(s)，非法配置返回 [`Backend::Invalid`]（不静默降级）。
    fn searxng(sources: &SearxngSources) -> Self {
        let Some(base_url) = sources
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
        else {
            return Self::Invalid {
                message: format!(
                    "SearXNG instance URL is empty. Set webSearch.searxng.baseUrl, \
                     {SEARXNG_BASE_URL_ENV}, or {SEARXNG_URL_ENV}."
                ),
            };
        };
        let base_url = base_url.trim_end_matches('/');
        // 允许直接粘贴 API 端点（`http://host:8080/search`）
        let base_url = base_url
            .strip_suffix("/search")
            .unwrap_or(base_url)
            .trim_end_matches('/');
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Self::Invalid {
                message: format!(
                    "webSearch.searxng.baseUrl must be an http(s) URL (got '{base_url}'), \
                     e.g. http://localhost:8080."
                ),
            };
        }
        if let Some(safe_search) = sources.safe_search {
            if safe_search > 2 {
                return Self::Invalid {
                    message: format!(
                        "webSearch.searxng.safeSearch must be 0, 1, or 2 (got {safe_search})."
                    ),
                };
            }
        }
        Self::SearXng {
            base_url: base_url.to_string(),
            api_key: non_empty(sources.api_key.clone()),
            language: non_empty(sources.language.clone()),
            categories: non_empty(sources.categories.clone()),
            safe_search: sources.safe_search,
        }
    }

    fn endpoint(&self, tool: &str) -> Result<String, String> {
        match self {
            Self::Ollama { host } => Ok(format!("{host}/api/experimental/{tool}")),
            Self::DeepSeek { base_url, .. } => {
                let action = match tool {
                    "web_search" => "search",
                    "web_fetch" => "fetch",
                    _ => return Err(format!("Unsupported web tool '{tool}'.")),
                };
                Ok(format!("{base_url}/v1/tools/{action}"))
            }
            Self::SearXng { base_url, .. } => match tool {
                "web_search" => Ok(format!("{base_url}/search")),
                // SearXNG 没有 Fetch API：抓取后端由 `webFetch` 段决定
                "web_fetch" => Err(format!("Unsupported web tool '{tool}' for SearXNG.")),
                _ => Err(format!("Unsupported web tool '{tool}'.")),
            },
            Self::Invalid { message } => Err(message.clone()),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Ollama { .. } => "Ollama",
            Self::DeepSeek { .. } => "DeepSeek",
            Self::SearXng { .. } => "SearXNG",
            Self::Invalid { .. } => "web search",
        }
    }

    fn location(&self) -> &str {
        match self {
            Self::Ollama { host } => host,
            Self::DeepSeek { base_url, .. } => base_url,
            Self::SearXng { base_url, .. } => base_url,
            Self::Invalid { .. } => "",
        }
    }

    fn is_deepseek(&self) -> bool {
        matches!(self, Self::DeepSeek { .. })
    }

    fn is_searxng(&self) -> bool {
        matches!(self, Self::SearXng { .. })
    }

    /// SearXNG `/search` 的查询参数（`format=json` 必须有，否则实例返回 403）。
    ///
    /// SearXNG 没有"返回 N 条"的参数：每页条数由实例和引擎决定，
    /// `max_results` 因此由调用方在客户端截断。
    fn searxng_params(&self, query: &str) -> Vec<(&'static str, String)> {
        let mut params = vec![
            ("q", query.to_string()),
            ("format", "json".to_string()),
            ("pageno", "1".to_string()),
        ];
        if let Self::SearXng {
            language,
            categories,
            safe_search,
            ..
        } = self
        {
            if let Some(language) = language {
                params.push(("language", language.clone()));
            }
            if let Some(categories) = categories {
                params.push(("categories", categories.clone()));
            }
            if let Some(safe_search) = safe_search {
                params.push(("safesearch", safe_search.to_string()));
            }
        }
        params
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Trimmed, non-empty value (`None` for blank strings).
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 从 DeepSeek 的 OpenAI 兼容错误体中提取 `error.message`。
fn deepseek_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let message = value.get("error")?.get("message")?.as_str()?.trim();
    (!message.is_empty()).then(|| message.to_string())
}

/// 把工具参数 `max_results` 映射为要返回的条数（1～[`MAX_RESULT_COUNT`]）：
/// DeepSeek 用它填 `count`，SearXNG 用它截断客户端结果。
fn count_from_max_results(max_results: &Value) -> Result<u64, String> {
    let Some(count) = max_results.as_f64() else {
        return Err("web_search max_results must be a number.".into());
    };
    if !count.is_finite() || count < 1.0 {
        return Err("web_search max_results must be at least 1.".into());
    }
    Ok((count.trunc() as u64).min(MAX_RESULT_COUNT))
}

/// 按 DeepSeek Search API 的约束校验 `query`：1～128 个 Unicode 字符且不能
/// 全为空白（超限时 API 返回 400，这里提前给出可执行的提示）。
fn deepseek_query(query: &str) -> Result<&str, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("web_search query must not be blank.".into());
    }
    let length = query.chars().count();
    if length > DEEPSEEK_MAX_QUERY_CHARS {
        return Err(format!(
            "web_search query must be at most {DEEPSEEK_MAX_QUERY_CHARS} characters \
             (got {length})."
        ));
    }
    Ok(query)
}

/// 校验 SearXNG 查询：只要求非空白（SearXNG 没有长度上限）。
fn searxng_query(query: &str) -> Result<&str, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("web_search query must not be blank.".into());
    }
    Ok(query)
}

/// SearXNG 文档中按状态码给出的可执行建议：403（`search.formats` 没开
/// `json`，最常见的坑）、404（`baseUrl` 不是实例根地址）、429（实例限流）
/// 与 5xx（实例自身故障）。其余状态码返回 `None`，走通用错误路径。
fn searxng_status_hint(status: reqwest::StatusCode) -> Option<String> {
    let code = status.as_u16();
    Some(match code {
        403 => "SearXNG rejected the request (HTTP 403): the instance most likely has the JSON \
                output format disabled. Add `json` under `search.formats` in its settings.yml, \
                restart it, and verify with `curl '<baseUrl>/search?q=test&format=json'`."
            .to_string(),
        404 => "SearXNG returned HTTP 404 (no /search route). Check webSearch.searxng.baseUrl: it \
                must point at the instance root, e.g. http://localhost:8080."
            .to_string(),
        429 => "SearXNG rate limit (HTTP 429): the instance limiter (`server.limiter`) or a \
                fronting proxy is blocking automated requests. Wait before retrying, or disable \
                the limiter."
            .to_string(),
        500..=599 => format!(
            "SearXNG server error (HTTP {code}). Check the instance logs and retry after a short \
             delay."
        ),
        _ => return None,
    })
}

/// 读取非 2xx 的响应体（最多 4 KiB：错误文案用不到更多，也不用为了一条
/// 错误信息把整张错误页下下来）。
async fn error_body(mut response: reqwest::Response) -> String {
    const LIMIT: usize = 4 * 1024;
    let mut buffer: Vec<u8> = Vec::new();
    while buffer.len() < LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = LIMIT - buffer.len();
                buffer.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buffer).trim().to_string()
}

/// 非 2xx 响应体的兜底：空 body 用状态码的 reason phrase（对齐 TS
/// `errorText || response.statusText`）。
fn detail_or_reason(raw: &str, status: reqwest::StatusCode) -> String {
    if raw.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("unknown error")
            .to_string()
    } else {
        raw.to_string()
    }
}

/// 超时文案里的时长（≥1s 用秒，否则用毫秒）。
fn describe_timeout(timeout: Duration) -> String {
    if timeout.as_secs() >= 1 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

/// DeepSeek 文档中按状态码给出的可执行建议（402/403/404/408/413/429/5xx）。
/// 其余状态码返回 `None`，由通用错误路径带上 API 的 `error.message`。
fn deepseek_status_hint(status: reqwest::StatusCode) -> Option<String> {
    let code = status.as_u16();
    Some(match code {
        402 => "DeepSeek account has insufficient balance (HTTP 402). Top up at \
                https://platform.deepseek.com and retry."
            .to_string(),
        403 => "DeepSeek Fetch was rejected by its safety policy (HTTP 403). Try a different \
                URL."
            .to_string(),
        404 => "DeepSeek Fetch could not retrieve usable page content (HTTP 404): the URL may \
                be unavailable, blocked, or have no extractable text."
            .to_string(),
        408 => "DeepSeek timed out reading the request body (HTTP 408). Retry after a short \
                delay."
            .to_string(),
        413 => "Request body exceeds DeepSeek's size limit (HTTP 413).".to_string(),
        429 => "DeepSeek rate limit exceeded (HTTP 429). Retry after a short delay.".to_string(),
        500..=599 => format!("DeepSeek server error (HTTP {code}). Retry after a short delay."),
        _ => return None,
    })
}

// ============================================================================
// WebSearchExtension
// ============================================================================

/// web_search / web_fetch 扩展：通过 SearXNG、DeepSeek Search API 或本地
/// Ollama 提供实时搜索与网页抓取。
pub struct WebSearchExtension {
    backend: Backend,
    fetch_backend: FetchTarget,
    client: reqwest::Client,
    timeout: Duration,
}

impl WebSearchExtension {
    /// 只用环境变量创建扩展（`PI_WEB_SEARCH_PROVIDER` 等）。
    #[must_use]
    pub fn new() -> Self {
        Self::from_config(&WebSearchConfig::default())
    }

    /// 按 settings 的 `webSearch` / `webFetch` 两段创建扩展；未配置的项回落到
    /// 环境变量与内置默认。
    #[must_use]
    pub fn from_configs(search: &WebSearchConfig, fetch: &WebFetchConfig) -> Self {
        let sources = BackendSources::from_config(search);
        let backend = sources.resolve();
        let fetch_backend = sources.resolve_fetch(&FetchSources::from_config(fetch), &backend);
        Self {
            backend,
            fetch_backend,
            client: reqwest::Client::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// 只按 settings 的 `webSearch` 段创建扩展（`webFetch` 取默认：`auto`），
    /// 抓取后端跟着搜索后端走。
    #[must_use]
    pub fn from_config(config: &WebSearchConfig) -> Self {
        Self::from_configs(config, &WebFetchConfig::default())
    }

    /// 强制使用指定 Ollama 地址（测试用；也可用于配置远程端点）。
    #[must_use]
    pub fn with_host(mut self, host: &str) -> Self {
        self.backend = Backend::ollama(Some(host));
        self.fetch_backend = FetchTarget::Api(self.backend.clone());
        self
    }

    /// 强制使用 DeepSeek 后端（测试用；也可用于配置自定义网关）。
    #[must_use]
    pub fn with_deepseek(mut self, api_key: &str, base_url: &str) -> Self {
        self.backend = Backend::deepseek(Some(base_url), api_key);
        self.fetch_backend = FetchTarget::Api(self.backend.clone());
        self
    }

    /// 指定单次请求超时（测试用）。
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 强制使用 SearXNG 后端（测试用；也可用于临时指向某个实例）。
    #[must_use]
    pub fn with_searxng(mut self, base_url: &str) -> Self {
        self.backend = Backend::searxng(&SearxngSources {
            base_url: Some(base_url.to_string()),
            ..Default::default()
        });
        // SearXNG 没有 Fetch API：抓取保持"无可用后端"，直到另外配置 webFetch
        self.fetch_backend = FetchTarget::Invalid {
            message: NO_FETCH_BACKEND.to_string(),
        };
        self
    }

    /// POST JSON 到 Ollama / DeepSeek 后端，返回已解析的 JSON 值。
    ///
    /// 错误映射：
    /// - Ollama 连接失败 → 原版 `Could not connect to Ollama …` 文案
    /// - DeepSeek 连接失败 → 提示检查网络 / `DEEPSEEK_BASE_URL`
    /// - 401 → Ollama 提示 `ollama signin`；DeepSeek 提示设置 API key
    /// - 其他非 2xx → `{Tool} API error (status {N}): {detail}`
    /// - 超时 → 明确的超时消息（pi-rs 增强）
    async fn post(&self, backend: &Backend, tool: &str, body: Value) -> Result<Value, String> {
        let url = backend.endpoint(tool)?;
        let label = backend.label();

        let mut request = self.client.post(&url).json(&body);
        if let Backend::DeepSeek { api_key, .. } = backend {
            request = request.bearer_auth(api_key);
        }

        let response = self.send(backend, tool, request).await?;
        response
            .json::<Value>()
            .await
            .map_err(|e| format!("Failed to parse {tool} response from {label}: {e}"))
    }

    /// `GET {base}/search?…` 拿到 SearXNG 的 JSON 结果。
    ///
    /// 实例没启用 `json` 格式时会返回 403（见 [`searxng_status_hint`]）；
    /// 返回 200 但不是 JSON 时，几乎都是拿到的 HTML 页面，这里同样把
    /// 「检查 search.formats」写进错误。
    async fn searxng_search(&self, params: &[(&'static str, String)]) -> Result<Value, String> {
        let url = self.backend.endpoint("web_search")?;
        let location = self.backend.location();

        let mut request = self.client.get(&url).query(params);
        if let Backend::SearXng {
            api_key: Some(api_key),
            ..
        } = &self.backend
        {
            // SearXNG 不校验凭据；这一层给"实例前面有反向代理/网关"的部署用
            request = request.bearer_auth(api_key);
        }

        let response = self.send(&self.backend, "web_search", request).await?;
        response.json::<Value>().await.map_err(|e| {
            format!(
                "Failed to parse web_search response from SearXNG at {location}: {e}. Make sure \
                 the instance enables `json` in `search.formats`."
            )
        })
    }

    /// 发送请求并处理超时 / 连接失败 / 非 2xx（三个后端共用的错误映射）。
    async fn send(
        &self,
        backend: &Backend,
        tool: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        let label = backend.label();
        let location = backend.location();
        let response = timeout(self.timeout, request.send())
            .await
            .map_err(|_| {
                format!(
                    "{tool} request to {label} at {location} timed out after {}.",
                    describe_timeout(self.timeout)
                )
            })?
            .map_err(|e| self.request_error(backend, tool, &e))?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let raw = error_body(response).await;
        Err(self.status_error(backend, tool, status, &raw))
    }

    /// 连接/传输失败的文案（连接失败按后端给出不同的排查方向）。
    fn request_error(&self, backend: &Backend, tool: &str, error: &reqwest::Error) -> String {
        let label = backend.label();
        let location = backend.location();
        if !error.is_connect() {
            return format!("{tool} request to {label} at {location} failed: {error}");
        }
        match backend {
            Backend::SearXng { .. } => format!(
                "Could not connect to SearXNG at {location}. Make sure the instance is running \
                 and reachable (check webSearch.searxng.baseUrl / {SEARXNG_BASE_URL_ENV})."
            ),
            Backend::DeepSeek { .. } => format!(
                "Could not connect to DeepSeek at {location}. Check your network connection or \
                 {DEEPSEEK_BASE_URL_ENV}."
            ),
            _ => format!(
                "Could not connect to Ollama at {location}. Make sure Ollama is running and \
                 {tool} is enabled."
            ),
        }
    }

    /// 非 2xx 的错误文案：401 与文档给出的状态码按后端给可执行建议，其余
    /// 走 `{Tool} API error (status N): {body || statusText}`。
    fn status_error(
        &self,
        backend: &Backend,
        tool: &str,
        status: reqwest::StatusCode,
        raw: &str,
    ) -> String {
        match backend {
            Backend::Ollama { .. } => {
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return "Unauthorized. Run `ollama signin` to authenticate.".to_string();
                }
                format!(
                    "{tool} API error (status {}): {}",
                    status.as_u16(),
                    detail_or_reason(raw, status)
                )
            }
            Backend::DeepSeek { .. } => {
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return format!(
                        "Unauthorized. DeepSeek API key is invalid or missing. Set \
                         {DEEPSEEK_API_KEY_ENV}."
                    );
                }
                let detail = deepseek_error_message(raw);
                if let Some(hint) = deepseek_status_hint(status) {
                    // Keep the API's own message (it carries `request_id` on
                    // billing errors) alongside the actionable hint.
                    return match detail {
                        Some(detail) => format!("{hint} (API: {detail})"),
                        None => hint,
                    };
                }
                let detail = detail.unwrap_or_else(|| detail_or_reason(raw, status));
                format!("{tool} API error (status {}): {detail}", status.as_u16())
            }
            Backend::SearXng { .. } => {
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return format!(
                        "Unauthorized. The SearXNG instance requires authentication. Set \
                         webSearch.searxng.apiKey ({SEARXNG_API_KEY_ENV}); it is sent as \
                         `Authorization: Bearer`."
                    );
                }
                if let Some(hint) = searxng_status_hint(status) {
                    return hint;
                }
                format!(
                    "{tool} API error (status {}): {}",
                    status.as_u16(),
                    detail_or_reason(raw, status)
                )
            }
            Backend::Invalid { message } => message.clone(),
        }
    }

    /// 执行搜索（对齐原版 web_search 工具的 execute）。
    ///
    /// DeepSeek 侧只发 `query` + `count`：`need_content` 保持默认 `false`
    /// （正文不计费差异，但 `summary` 本就是给模型读的长摘要，正文没有额外
    /// 价值）；`ori_question` / `localization` 是宿主侧信息，工具参数里没有
    /// 对应字段。SearXNG 侧没有条数参数，`max_results` 在客户端截断。
    async fn run_search(&self, query: &str, max_results: &Value) -> Result<ToolCallOutput, String> {
        let data = if self.backend.is_searxng() {
            let limit = count_from_max_results(max_results)?;
            let params = self.backend.searxng_params(searxng_query(query)?);
            let mut data = self.searxng_search(&params).await?;
            if let Some(results) = data.get_mut("results").and_then(Value::as_array_mut) {
                results.truncate(limit as usize);
            }
            data
        } else {
            let body = if self.backend.is_deepseek() {
                json!({
                    "query": deepseek_query(query)?,
                    "count": count_from_max_results(max_results)?,
                })
            } else {
                json!({ "query": query, "max_results": max_results })
            };
            self.post(&self.backend, "web_search", body).await?
        };

        // 保留 API 原始结果（DeepSeek 还会返回 rerank_score / site_name /
        // date / authority 等字段），供 details 消费方使用。
        let raw_results = data.get("results").cloned().unwrap_or_else(|| json!([]));
        let parsed: Vec<SearchResult> = serde_json::from_value(raw_results.clone())
            .map_err(|e| format!("Failed to parse web_search response: {e}"))?;

        let formatted = if parsed.is_empty() {
            "No results found.".to_string()
        } else {
            parsed
                .iter()
                .enumerate()
                .map(|(i, r)| format!("{}. {}\n   URL: {}\n   {}", i + 1, r.title, r.url, r.body()))
                .collect::<Vec<_>>()
                .join("\n\n")
        };

        Ok(text_response(formatted, json!({ "results": raw_results })))
    }

    /// 执行抓取：原版 web_fetch 工具的 execute。
    ///
    /// 抓取后端由 `webFetch` 段独立选择（见 [`FetchTarget`]）：Crawl4AI 实例，
    /// 或搜索后端自带的 Fetch API。
    async fn run_fetch(&self, url: &str) -> Result<ToolCallOutput, String> {
        let parsed: FetchResponse = match &self.fetch_backend {
            FetchTarget::Crawl4ai(service) => self.crawl4ai_fetch(service, url).await?,
            FetchTarget::Api(backend) => {
                let data = self
                    .post(backend, "web_fetch", json!({ "url": url }))
                    .await?;
                serde_json::from_value(data)
                    .map_err(|e| format!("Failed to parse web_fetch response: {e}"))?
            }
            FetchTarget::Invalid { message } => return Err(message.clone()),
        };

        let mut lines = vec![
            format!("Title: {}", parsed.title),
            String::new(),
            "Content:".to_string(),
            parsed.content.clone(),
            String::new(),
            format!("Links found: {}", parsed.links.len()),
        ];
        lines.extend(parsed.links.iter().take(10).map(|l| format!("  - {l}")));
        let formatted = lines.join("\n");

        Ok(text_response(
            formatted,
            json!({ "title": parsed.title, "content": parsed.content, "links": parsed.links }),
        ))
    }
}

impl WebSearchExtension {
    /// `POST {endpoint}`，body `{url, f[, q]}`，返回干净正文 Markdown。
    ///
    /// 响应约定（Crawl4AI `/md` 实测）：`{url, filter, query, cache, markdown,
    /// success}`；同时容忍直接返回纯 Markdown 文本（非 JSON）。
    async fn crawl4ai_fetch(
        &self,
        service: &Crawl4aiService,
        url: &str,
    ) -> Result<FetchResponse, String> {
        let endpoint = service.url();
        let endpoint = endpoint.as_str();
        let payload = match service.endpoint {
            // `/crawl`：Crawl4AI 的完整 JSON 结果（正文 + title + links）
            Crawl4aiEndpoint::Crawl => json!({ "urls": [url] }),
            // `/md`：只要正文，但可以用 f/q 做内容过滤
            Crawl4aiEndpoint::Md => {
                let mut payload = json!({ "url": url, "f": service.filter.as_str() });
                // `q` 只在 bm25 档（按关键词截取）有意义
                if service.filter == Crawl4aiFilter::Bm25 {
                    if let Some(query) = service.query.as_deref() {
                        payload["q"] = json!(query);
                    }
                }
                payload
            }
        };

        let mut request = self.client.post(endpoint).json(&payload);
        if let Some(api_key) = service.api_key.as_deref() {
            request = request.bearer_auth(api_key);
        }

        let response = timeout(self.timeout, request.send())
            .await
            .map_err(|_| {
                format!(
                    "web_fetch request to the Crawl4AI instance at {endpoint} timed out after {}.",
                    describe_timeout(self.timeout)
                )
            })?
            .map_err(|e| {
                if e.is_connect() {
                    format!(
                        "Could not connect to the Crawl4AI instance at {endpoint}. Check \
                         webFetch.crawl4ai.baseUrl / {CRAWL4AI_BASE_URL_ENV}."
                    )
                } else {
                    format!("web_fetch request to the Crawl4AI instance at {endpoint} failed: {e}")
                }
            })?;

        let status = response.status();
        if !status.is_success() {
            let raw = error_body(response).await;
            return Err(crawl4ai_status_error(status, &raw));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        // 没有 Content-Type 时按 JSON 处理（服务的标准响应就是 JSON）
        let is_json = content_type.is_empty() || content_type.contains("json");
        let body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read web_fetch response: {e}"))?;
        let value = if is_json {
            serde_json::from_str::<Value>(&body).map_err(|e| {
                format!("Failed to parse web_fetch response from the Crawl4AI instance: {e}")
            })?
        } else {
            Value::String(body)
        };
        match service.endpoint {
            Crawl4aiEndpoint::Md => crawl4ai_md_response(&value, url),
            Crawl4aiEndpoint::Crawl => crawl4ai_crawl_response(&value, url),
        }
    }
}

/// 解析 `/crawl` 的完整 JSON 结果：
/// `{success, results: [{success, markdown: {fit_markdown, raw_markdown},
/// metadata: {title}, links: {internal: [{href}], external: [{href}]}}]}`。
///
/// `fit_markdown`（实例启用 fit 生成时才有）优先，否则用 `raw_markdown`。
fn crawl4ai_crawl_response(value: &Value, url: &str) -> Result<FetchResponse, String> {
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        let detail = value
            .get("detail")
            .or_else(|| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("no detail provided");
        return Err(format!(
            "The Crawl4AI instance failed to crawl {url}: {detail}"
        ));
    }
    let result = value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .ok_or_else(|| format!("The Crawl4AI instance returned no result for {url}."))?;
    if result.get("success").and_then(Value::as_bool) == Some(false) {
        let detail = result
            .get("error_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
            .unwrap_or("no error message provided");
        return Err(format!(
            "The Crawl4AI instance failed to crawl {url}: {detail}"
        ));
    }

    let markdown = result.get("markdown");
    let markdown_field = |key: &str| {
        markdown
            .and_then(|markdown| markdown.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    // 兼容旧版把 markdown 直接当字符串返回
    let content = markdown_field("fit_markdown")
        .or_else(|| markdown_field("raw_markdown"))
        .or_else(|| markdown.and_then(Value::as_str))
        .or_else(|| result.get("fit_html").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    if content.is_empty() {
        return Err(format!(
            "The Crawl4AI instance returned no content for {url}."
        ));
    }

    let title = result
        .pointer("/metadata/title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .or_else(|| markdown_title(&content))
        .unwrap_or_default();

    Ok(FetchResponse {
        title,
        content,
        links: crawl4ai_links(result),
    })
}

/// 汇总 `/crawl` 返回的 internal + external 链接（去重、只留 http(s)）。
fn crawl4ai_links(result: &Value) -> Vec<String> {
    let mut links: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for group in ["internal", "external"] {
        let Some(entries) = result
            .pointer(&format!("/links/{group}"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for entry in entries {
            let Some(href) = entry.get("href").and_then(Value::as_str) else {
                continue;
            };
            let href = href.trim();
            if !(href.starts_with("http://") || href.starts_with("https://")) {
                continue;
            }
            if links.len() >= MAX_LINKS {
                return links;
            }
            if seen.insert(href.to_string()) {
                links.push(href.to_string());
            }
        }
    }
    links
}

/// 解析 Crawl4AI `/md` 的响应体：优先 `markdown` 字段（兼容 `content` / `md` /
/// `text` 与纯文本响应），标题取响应里的 `title`，否则取正文第一行 `# H1`。
fn crawl4ai_md_response(value: &Value, url: &str) -> Result<FetchResponse, String> {
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        let detail = ["error", "message", "detail"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
            .unwrap_or("no detail provided");
        return Err(format!(
            "The Crawl4AI instance failed to extract {url}: {detail}"
        ));
    }
    let content = ["markdown", "content", "md", "text"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .or_else(|| value.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if content.is_empty() {
        return Err(format!(
            "The Crawl4AI instance returned no content for {url}."
        ));
    }
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .or_else(|| markdown_title(&content))
        .unwrap_or_default();
    Ok(FetchResponse {
        title,
        content,
        // 抽取服务只返回正文，不返回链接列表
        links: Vec::new(),
    })
}

/// 从 Markdown 正文里取标题：第一行 `# 标题`（Crawl4AI 常在 H1 前先放导航
/// 文本，所以往后多看几行）。
fn markdown_title(content: &str) -> Option<String> {
    content
        .lines()
        .take(100)
        .map(str::trim)
        .find_map(|line| line.strip_prefix("# "))
        .map(strip_markdown_links)
        .map(|title| {
            title
                .trim()
                .trim_end_matches(['¶', '#', '*', ':', ' '])
                .trim()
                .to_string()
        })
        .filter(|title| !title.is_empty())
}

/// 把 `[label](target)` 还原成 `label`（标题里常带锚点链接）。
fn strip_markdown_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        let Some(label_end) = rest[start..].find(']') else {
            break;
        };
        let label = &rest[start + 1..start + label_end];
        let after = start + label_end + 1;
        if rest[after..].starts_with('(') {
            let Some(target_end) = rest[after..].find(')') else {
                break;
            };
            out.push_str(&rest[..start]);
            out.push_str(label);
            rest = &rest[after + target_end + 1..];
        } else {
            out.push_str(&rest[..start + 1]);
            rest = &rest[start + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Crawl4AI `/md` 的非 2xx 文案（401/422 的语义与搜索后端不同）。
fn crawl4ai_status_error(status: reqwest::StatusCode, raw: &str) -> String {
    let code = status.as_u16();
    let hint = match code {
        401 | 403 => Some(format!(
            "The Crawl4AI instance rejected the credentials (HTTP {code}). Set \
             webFetch.crawl4ai.apiKey or {CRAWL4AI_TOKEN_ENV}."
        )),
        404 => Some(
            "The Crawl4AI instance has no /md endpoint (HTTP 404). Check \
             webFetch.crawl4ai.baseUrl."
                .to_string(),
        ),
        422 => Some(
            "The Crawl4AI instance rejected the request parameters (HTTP 422): check \
             webFetch.crawl4ai.filter (fit/raw/bm25/llm) and, for bm25, webFetch.crawl4ai.query."
                .to_string(),
        ),
        429 => Some(
            "The Crawl4AI instance is rate limited (HTTP 429). Wait before retrying.".to_string(),
        ),
        500..=599 => Some(format!(
            "The Crawl4AI instance failed (HTTP {code}). Check its logs and retry after a short \
             delay."
        )),
        _ => None,
    };
    let detail = raw.trim();
    match (hint, detail.is_empty()) {
        (Some(hint), false) => format!("{hint} (body: {detail})"),
        (Some(hint), true) => hint,
        (None, _) => format!(
            "web_fetch API error (status {code}): {}",
            detail_or_reason(detail, status)
        ),
    }
}

impl Default for WebSearchExtension {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HookHandler for WebSearchExtension {
    fn name(&self) -> &str {
        "web_search"
    }

    fn register_tools(&self, tools: &mut ToolRegistry) {
        tools.register(
            "web_search",
            ToolDefinition {
                name: "web_search".into(),
                label: Some("Web Search".into()),
                description: "Search the web for real-time information. Uses the configured \
                    SearXNG instance, the DeepSeek Search API when a DeepSeek API key is \
                    configured, or a local Ollama instance's web_search API."
                    .into(),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The search query to execute",
                        },
                        "max_results": {
                            "type": "number",
                            "description": "Maximum number of search results to return (default: 5, max: 50)",
                            "default": DEFAULT_MAX_RESULTS,
                        },
                    },
                    "required": ["query"],
                })),
                ..Default::default()
            },
        );
        tools.register(
            "web_fetch",
            ToolDefinition {
                name: "web_fetch".into(),
                label: Some("Web Fetch".into()),
                description: "Fetch and extract text content from a web page URL. Uses the \
                    DeepSeek Fetch API when a DeepSeek API key is configured, otherwise a \
                    local Ollama instance's web_fetch API. Not available with the SearXNG \
                    backend (it only provides search)."
                    .into(),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "URL to fetch and extract content from",
                        },
                    },
                    "required": ["url"],
                })),
                ..Default::default()
            },
        );
    }

    async fn handle_tool_call(
        &self,
        tool_name: &str,
        params: Value,
        _ctx: &ExtensionContext,
        _invocation: &pi_extension_api::ToolInvocation,
    ) -> Option<ToolCallOutput> {
        match tool_name {
            "web_search" => {
                let Some(query) = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                else {
                    return Some(error_output(
                        "web_search requires a 'query' string parameter.",
                    ));
                };
                let max_results = params
                    .get("max_results")
                    .cloned()
                    .unwrap_or_else(|| json!(DEFAULT_MAX_RESULTS));
                Some(match self.run_search(&query, &max_results).await {
                    Ok(output) => output,
                    Err(msg) => error_output(msg),
                })
            }
            "web_fetch" => {
                let Some(url) = params
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                else {
                    return Some(error_output("web_fetch requires a 'url' string parameter."));
                };
                Some(match self.run_fetch(&url).await {
                    Ok(output) => output,
                    Err(msg) => error_output(msg),
                })
            }
            _ => None,
        }
    }
}

/// 成功输出：文本 content + details（对齐原版返回结构）。
fn text_response(text: String, details: Value) -> ToolCallOutput {
    ToolCallOutput {
        content: vec![json!({ "type": "text", "text": text })],
        details: Some(details),
        is_error: false,
        terminate: None,
    }
}

/// 错误输出：错误文本作为 content，`is_error: true`。
fn error_output(message: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        content: vec![json!({ "type": "text", "text": message.into() })],
        details: None,
        is_error: true,
        terminate: None,
    }
}

#[cfg(test)]
mod tests;
