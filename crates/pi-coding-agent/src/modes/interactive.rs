//! Interactive TUI mode — Elm architecture with Action/Effect dispatch
//! (layout mirrors grok-build's pager): event sources → `update` (pure: mutates
//! `AppState`, returns `Effect`s) → `execute_effect` (async side effects). Only
//! the event loop touches channels / the agent.
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Instant;

use crossterm::style::Stylize;
use pi_agent_core::agent::Agent;
use pi_agent_core::types::AgentMessage;
use pi_tui::app;
use tokio::sync::Mutex;

use crate::core::agent_session::{AgentSession, AgentSessionEvent, CompactionReason};
use crate::core::auth_storage::{AuthCredential, AuthStorage};
use crate::core::extensions::ExtensionUIContext;
use crate::core::model_resolver::DEFAULT_MODEL_PER_PROVIDER;
use crate::core::provider_display_names::get_provider_display_name;
use crate::core::session_manager::SessionManager;
use crate::core::settings_manager::{
    CacheWarmingMode, DefaultProjectTrust, FollowUpMode, SteeringMode, TransportSetting,
};

#[cfg(feature = "mcp")]
mod mcp_ui;
mod selectors;

use selectors::{ModelChoice, SelectorItem, SelectorState, SessionChoice};

const DOUBLE_CTRL_C_WINDOW_MS: u64 = 500;
const SPINNER_TICK_MS: u64 = 100;

/// Minimum interval between redraws triggered purely by streaming updates.
/// Deltas keep accumulating in the model (each `StreamText` update is cheap),
/// but a fast provider cannot force a full markdown re-render per token; the
/// event loop still redraws immediately for input (e.g. scrolling while a
/// response is streaming).
const STREAM_FRAME_INTERVAL_MS: u64 = 16;

// ============================================================================
// AgentCmd — commands that need the session mutex (executed by the
// background task, which holds the lock across an agent run)
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
enum AgentCmd {
    SendMessage(String),
    AbortBash,
    SetModel(String, String),
    CycleModel(String),
    CycleThinkingLevel,
    /// `/thinking <level>`: set an explicit thinking level.
    SetThinkingLevel(String),
    /// `/thinking` / selector: open the thinking-level selector, or with a
    /// search term validate + apply an explicit level (TS handleThinkingCommand).
    OpenThinkingSelector(Option<String>),
    /// Selector Ctrl+S: set the selected thinking level as default (persist).
    SetDefaultThinkingLevel(String),
    /// `/model` / Ctrl+L: open the model selector, or with a search term apply
    /// an exact match / open prefilled (TS handleModelCommand).
    OpenModelSelector(Option<String>),
    /// Model selector Ctrl+S: select and persist the default model.
    SetDefaultModel(String, String),
    /// `/settings`: open the interactive settings selector.
    OpenSettingsSelector,
    /// `/resume` with no args: open the searchable session selector.
    OpenSessionSelector,
    /// `/theme` with no args / selector: open the theme selector.
    OpenThemeSelector {
        current: String,
    },
    /// Theme selection / `/theme <name>`: persist the settings value.
    SetThemeSetting(String),
    /// Ctrl+T / settings selector: persist `hideThinkingBlock`.
    SetHideThinkingBlock(bool),
    /// Settings selector value change: persist/apply one setting.
    UpdateSetting {
        id: String,
        value: String,
    },
    /// `/export [path]`: export the session to HTML.
    ExportSession(Option<String>),
    NewSession(Option<String>),
    SetSessionName(String),
    ExtensionCommand(String, String),
    ReloadExtensions,
    /// Esc 中断后：把排队 steering/follow-up 文本（+ 当前编辑器文本）还原
    /// 回编辑器（TS `restoreQueuedMessagesToEditor` 的编辑器部分）。参数为
    /// Esc 按下时输入框里的文本。
    RestoreQueuedToEditor(String),
    /// `/copy`：复制最后一条 assistant 消息到系统剪贴板（TS
    /// `handleCopyCommand`）。
    CopyLastMessage,
    /// App-owned 选区复制（TS copy-on-select 松手 / Ctrl+X 的
    /// `preferSelection` 分支）：写系统剪贴板并回显结果。
    CopySelection(String),
    /// 排队消息在无活动 run 时入队（按键到 effect 执行之间的窗口）：触发
    /// settled 续跑消费队列（TS 由 run 自己的 settled 循环消费）。
    RunSettledContinuations,
    /// `/compact [instructions]`（TS `handleCompactCommand` →
    /// `session.compact()`）：压缩会发 CompactionStart/End 事件（错误也经
    /// 事件回显，TS 忽略返回值）。经 Effect 先 abort 在飞 run（TS
    /// compact() 同款）再由任务排队执行。
    Compact {
        instructions: Option<String>,
    },
    /// 压缩结束后按序投递压缩期间排队的消息（TS `flushCompactionQueue`）。
    FlushCompactionQueue {
        messages: Vec<(String, bool)>,
        will_retry: bool,
    },
    /// Alt+Up（TS `app.message.dequeue`）取回队列文本后：同步清空会话层
    /// 队列镜像并发出 QueueUpdate（把 pending 显示归零）。
    SyncQueueMirrors,
    /// `/login <provider>` 提交密钥后：写入 auth.json（TS
    /// `showApiKeyLoginDialog` → `loginProvider` → `completeProviderAuthentication`）。
    LoginApiKey {
        provider: String,
        key: String,
    },
    /// `/logout [provider]`：删除 auth.json 存储的凭据（TS `/logout` →
    /// `showOAuthSelector("logout")`）。provider 为空时列出已存凭据。
    LogoutProvider {
        provider: String,
    },
    /// `/session`: print prompt-cache warming status (TS `/session`).
    SessionStatus,
    /// `/resume [id|path]`: list sessions or switch to one.
    ResumeList(Option<String>),
    /// `/import <path>`: replace the current session with a saved JSONL file.
    ImportSession(String),
    /// `/debug`: print runtime/session diagnostics.
    DebugInfo,
}

// ============================================================================
// Action — everything the event loop observes, normalized to one enum
// ============================================================================

enum Action {
    /// A pressed key (release events are filtered before dispatch).
    Key(crossterm::event::KeyEvent),
    /// Agent events already converted to pi-tui messages by the bridge.
    Agent(pi_tui::Msg),
    /// Extension UI bridge requests (notify/dialogs/editor text).
    Ui(UiAction),
    /// Spinner/streaming tick.
    Tick,
}

// ============================================================================
// Effect — side effects requested by `update`, executed by the event loop
// ============================================================================

// Effect 是内部私有枚举：derive Debug/PartialEq 仅为测试断言服务，
// 无行为影响。
#[derive(Debug, PartialEq)]
enum Effect {
    /// Send a command to the agent background task (session-locked).
    AgentCommand(AgentCmd),
    /// Abort the running agent directly (never through the session mutex —
    /// the lock is held for the whole run by `prompt()`).
    Abort,
    /// Esc 中断（参数为按下时编辑器里已有的文本）：先清掉 agent 队列再中止
    /// run，随后把排队 steering/follow-up 文本还原回编辑器（对齐 TS
    /// `restoreQueuedMessagesToEditor({ abort: true })`）。
    AbortAndClearQueues(String),
    /// Alt+Up 取回排队消息（TS `handleDequeue` →
    /// `restoreQueuedMessagesToEditor` 无 abort 变体）：清空 agent 队列 +
    /// 会话队列镜像，pending 显示同步归零。
    ClearAgentQueues,
    /// Esc 在压缩进行中（TS compaction_start 把 onEscape 换成
    /// `abortCompaction`）：无锁中止压缩请求本身，不碰 run。
    AbortCompaction,
    /// Esc 在自动重试退避中（TS auto_retry_start 把 onEscape 换成
    /// `abortRetry`）：无锁中止退避，`AutoRetryEnd(success=false)` 清 UI。
    AbortRetry,
    /// `/compact [instructions]`（TS `handleCompactCommand`）：先无锁 abort
    /// 在飞 run（TS compact() 同款）再由任务执行压缩。
    Compact { instructions: Option<String> },
    /// 按键时刻的 steering 入队（TS Enter-streaming →
    /// `prompt(text, { streamingBehavior: "steer" })` → `_queueSteer`）。
    /// 必须绕过 session 锁：命令任务在整个 run 期间持有锁，经通道排队会
    /// 排到 run 结束之后，is_streaming 判定与 pending 显示都会失效。
    QueueSteer(String),
    /// 按键时刻的 follow-up 入队（TS Alt+Enter →
    /// `prompt(text, { streamingBehavior: "followUp" })` →
    /// `_queueFollowUp`，等当前 run 结束后再作为新 prompt 运行）。
    QueueFollowUp(String),
    /// 异步计算补全候选（slash fuzzy / 命令参数 / `@` 文件走查）。
    RequestCompletion(pi_tui::CompletionRequest),
}

// ============================================================================
// Extension UI bridge — requests from extensions rendered by the TUI
// ============================================================================

/// Requests the extension UI bridge sends to the event loop.
enum UiAction {
    Notify(String),
    SetStatus(String, String),
    /// Synchronous confirm: the reply uses a std channel because the
    /// `confirm` closure is a plain `Fn` (it blocks its worker thread with
    /// `recv_timeout`; the TUI event loop runs on another worker).
    Confirm {
        title: String,
        message: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    Select {
        title: String,
        options: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    Input {
        title: String,
        initial: String,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    SetEditorText(String),
    /// `ui.setWidget(key, lines?, {placement})`; `None` lines remove it.
    SetWidget {
        key: String,
        lines: Option<Vec<String>>,
        below_editor: bool,
    },
    SetWorkingMessage(Option<String>),
    SetWorkingVisible(bool),
    /// A built-in selector became available (models/settings/sessions were
    /// loaded by the agent task) and should open in the dock panel.
    OpenSelector(Box<SelectorState>),
    /// MCP manager events from async connection/sign-in work.
    #[cfg(feature = "mcp")]
    Mcp(mcp_ui::McpUiEvent),
}

/// An extension dialog the TUI is waiting for the user to answer.
enum PendingUi {
    Confirm {
        reply: std::sync::mpsc::Sender<bool>,
    },
    Select {
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    Input {
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    /// `/login <provider>`: the masked secret editor is open; the value is
    /// read from `AppMode::Secret` when the user submits.
    LoginApiKey { provider: String },
}

/// `ui.select` handler shape: title, options, payload → user choice.
type SelectFn = std::sync::Arc<
    dyn Fn(
            &str,
            &[String],
            Option<&serde_json::Value>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'static>>
        + Send
        + Sync,
>;

/// `ui.set_widget` handler shape (inline widgets are not rendered by the
/// minimal TUI — no-op bridge).
type WidgetFn =
    std::sync::Arc<dyn Fn(&str, Option<&[String]>, Option<&serde_json::Value>) + Send + Sync>;

/// `ui.editor` handler shape: title, prefill → user text.
type EditorFn = std::sync::Arc<
    dyn Fn(
            &str,
            Option<&str>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'static>>
        + Send
        + Sync,
>;

/// `ui.input` handler shape: title, initial text, payload → user text.
type InputFn = std::sync::Arc<
    dyn Fn(
            &str,
            Option<&str>,
            Option<&serde_json::Value>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'static>>
        + Send
        + Sync,
>;

/// Build the extension UI context wired to a TUI event stream.
/// Fire-and-forget calls (notify/status/editor text) become messages on the
/// stream; dialogs block until the user answers in the TUI.
fn create_tui_ui_context() -> (
    ExtensionUIContext,
    tokio::sync::mpsc::UnboundedSender<UiAction>,
    tokio::sync::mpsc::UnboundedReceiver<UiAction>,
    Arc<std::sync::Mutex<String>>,
) {
    use std::sync::Arc;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<UiAction>();
    // Live editor text for `ui.getEditorText` (TS returns the host editor's
    // current contents; the TUI loop refreshes this handle every frame).
    let editor_text: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));

    let notify = {
        let tx = tx.clone();
        Arc::new(move |title: &str, _payload: &serde_json::Value| {
            let _ = tx.send(UiAction::Notify(title.to_string()));
        })
    };
    let set_status = {
        let tx = tx.clone();
        Arc::new(move |status: &str, message: &str| {
            let _ = tx.send(UiAction::SetStatus(status.to_string(), message.to_string()));
        })
    };
    let confirm = {
        let tx = tx.clone();
        Arc::new(move |title: &str, message: &serde_json::Value| {
            let (reply, rx) = std::sync::mpsc::channel::<bool>();
            // 对齐 TS `ctx.ui.confirm(title, message: string)`：字符串值直接
            // 展开成纯文本，不做 JSON 序列化（否则弹窗里会带引号和 \n 转义）。
            let message = match message {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let _ = tx.send(UiAction::Confirm {
                title: title.to_string(),
                message,
                reply,
            });
            // Blocking wait (plain Fn, no async): the TUI event loop runs on
            // another worker thread and resolves the dialog. Times out to
            // false so a stuck dialog cannot wedge the extension forever.
            rx.recv_timeout(std::time::Duration::from_secs(120))
                .unwrap_or(false)
        })
    };
    let select = {
        let tx = tx.clone();
        let select: SelectFn = std::sync::Arc::new(
            move |title: &str, options: &[String], _opts: Option<&serde_json::Value>| {
                let tx = tx.clone();
                let title = title.to_string();
                let options = options.to_vec();
                Box::pin(async move {
                    let (reply, rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(UiAction::Select {
                        title,
                        options,
                        reply,
                    });
                    tokio::time::timeout(std::time::Duration::from_secs(120), rx)
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .flatten()
                })
            },
        );
        select
    };
    let input = {
        let tx = tx.clone();
        let input: InputFn = std::sync::Arc::new(
            move |title: &str, initial: Option<&str>, _opts: Option<&serde_json::Value>| {
                let tx = tx.clone();
                let title = title.to_string();
                let initial = initial.unwrap_or("").to_string();
                Box::pin(async move {
                    let (reply, rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(UiAction::Input {
                        title,
                        initial,
                        reply,
                    });
                    tokio::time::timeout(std::time::Duration::from_secs(120), rx)
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .flatten()
                })
            },
        );
        input
    };
    // `ui.editor(title, prefill?)`（TS `showExtensionEditor` →
    // `ExtensionEditorComponent`）：同一个多行编辑器 dock，默认文本为
    // prefill，Enter 提交 / Esc 取消。
    let editor = {
        let tx = tx.clone();
        let editor: EditorFn = std::sync::Arc::new(move |title: &str, prefill: Option<&str>| {
            let tx = tx.clone();
            let title = title.to_string();
            let initial = prefill.unwrap_or("").to_string();
            Box::pin(async move {
                let (reply, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(UiAction::Input {
                    title,
                    initial,
                    reply,
                });
                tokio::time::timeout(std::time::Duration::from_secs(120), rx)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten()
            })
        });
        editor
    };
    // `ui.setWidget(key, lines?, {placement})`: the TUI renders the lines above
    // or below the editor (TS `setWidget` with a string array).
    let set_widget: WidgetFn = {
        let tx = tx.clone();
        std::sync::Arc::new(
            move |key: &str, lines: Option<&[String]>, opts: Option<&serde_json::Value>| {
                let below_editor = opts
                    .and_then(|o| o.get("placement"))
                    .and_then(|p| p.as_str())
                    .map(|placement| placement == "belowEditor")
                    .unwrap_or(false);
                let _ = tx.send(UiAction::SetWidget {
                    key: key.to_string(),
                    lines: lines.map(<[String]>::to_vec),
                    below_editor,
                });
            },
        )
    };
    let set_working_message = {
        let tx = tx.clone();
        std::sync::Arc::new(move |message: Option<&str>| {
            let _ = tx.send(UiAction::SetWorkingMessage(message.map(str::to_string)));
        })
    };
    let set_working_visible = {
        let tx = tx.clone();
        std::sync::Arc::new(move |visible: bool| {
            let _ = tx.send(UiAction::SetWorkingVisible(visible));
        })
    };
    let get_editor_text = {
        let editor_text = Arc::clone(&editor_text);
        std::sync::Arc::new(move || {
            editor_text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
    };
    let set_title = Arc::new(|title: &str| {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(title));
    });
    let set_editor_text = {
        let tx = tx.clone();
        Arc::new(move |text: &str| {
            let _ = tx.send(UiAction::SetEditorText(text.to_string()));
        })
    };

    (
        ExtensionUIContext {
            get_editor_text,
            set_working_visible,
            set_working_message,
            notify,
            set_status,
            confirm,
            select,
            input,
            editor,
            set_widget,
            set_title,
            set_editor_text,
        },
        tx,
        rx,
        editor_text,
    )
}

// ============================================================================
// AppState — shared state (owns the pi-tui model)
// ============================================================================

struct AppState {
    model: pi_tui::Model,
    last_ctrl_c: Instant,
    /// TS `lastEscapeTime`：空编辑器双击 Esc（500ms 内）触发
    /// double-escape action（TS 默认弹 tree 选择器；本 port 未实现，
    /// 见 DEVIATIONS）。
    last_esc: Instant,
    /// app::update 产生的 pi-tui Cmd（当前只有补全请求），由 update 收集
    /// 成 Effect 交给事件循环执行。
    pending_cmds: Vec<pi_tui::Cmd>,
    quit: bool,
    /// Names of slash commands registered by extensions (snapshot taken at
    /// startup; used to route `/name` to the extension executor).
    ext_commands: Vec<String>,
    /// Names of `/skill:<name>` commands (snapshot taken at startup; used by
    /// `/help` to list available skills).
    skill_commands: Vec<String>,
    /// Extension dialog awaiting a user answer (at most one at a time).
    pending_ui: Option<PendingUi>,
    /// Extension UI channel, shared with async MCP manager work.
    ui_tx: Option<tokio::sync::mpsc::UnboundedSender<UiAction>>,
    /// `/mcp` manager state (interactive TUI only).
    #[cfg(feature = "mcp")]
    mcp_ui: Option<mcp_ui::McpUiState>,
    /// Session-owned MCP connections, reused by `/mcp`.
    #[cfg(feature = "mcp")]
    mcp_connections: Vec<crate::core::mcp_runtime::McpServerConnection>,
    /// Providers available for `/login <provider>` (`id`, display name),
    /// snapshot taken at startup (match TS `getLoginProviderOptions`).
    login_providers: Vec<(String, String)>,
    /// When the current streaming/working run started (for the status-bar
    /// elapsed timer).
    stream_started_at: Option<Instant>,
    /// Last time the session-derived status bar (context usage) was queried.
    last_status_refresh: Instant,
    /// 行级差分渲染器（对齐 TS TuiAltScreen.doRender）：整行比较、整行
    /// 重写，首帧/尺寸变化时全量清屏重绘。
    line_screen: pi_tui::line_screen::LineScreen,
    /// Built-in interactive selector currently open (model/thinking/theme/
    /// settings/session); rendered through `AppMode::Panel`.
    selector: Option<SelectorState>,
}

impl AppState {
    fn new(
        width: u16,
        height: u16,
        ext_commands: Vec<String>,
        skill_commands: Vec<String>,
    ) -> Self {
        let model = pi_tui::Model::new(width, height);
        Self {
            model,
            last_ctrl_c: Instant::now()
                - std::time::Duration::from_millis(DOUBLE_CTRL_C_WINDOW_MS + 100),
            last_esc: Instant::now()
                - std::time::Duration::from_millis(DOUBLE_CTRL_C_WINDOW_MS + 100),
            pending_cmds: Vec::new(),
            quit: false,
            ext_commands,
            skill_commands,
            pending_ui: None,
            ui_tx: None,
            #[cfg(feature = "mcp")]
            mcp_ui: None,
            #[cfg(feature = "mcp")]
            mcp_connections: Vec::new(),
            login_providers: Vec::new(),
            stream_started_at: None,
            last_status_refresh: Instant::now() - std::time::Duration::from_secs(10),
            line_screen: pi_tui::line_screen::LineScreen::new(),
            selector: None,
        }
    }
}

// ============================================================================
// update — pure: Action → (state mutation, effects)
// ============================================================================

/// Outcome of one [`update`] pass.
struct UpdateOutcome {
    effects: Vec<Effect>,
    /// Whether the view changed and needs a redraw.
    redraw: bool,
}

fn update(state: &mut AppState, action: Action) -> UpdateOutcome {
    match action {
        Action::Tick => {
            // The spinner only runs while the agent is working: streaming or
            // a tool call is in flight (finished tool rows stay in the
            // transcript but the agent is idle).
            let active = state.model.is_streaming
                || state.model.is_compacting
                || state.model.retry_status.is_some()
                || state.model.active_tools.iter().any(|t| {
                    matches!(
                        t.state,
                        pi_tui::app::ToolCallState::Running | pi_tui::app::ToolCallState::Pending
                    )
                });
            if active {
                app::update(&mut state.model, pi_tui::Msg::Tick);
            }
            // 选择拖拽到视口边缘的自动滚动（TS `autoScrollSelection` 的
            // 50ms interval，在这里由 tick 驱动）。
            let scrolled = if state.model.selection_auto_scroll_active() {
                state.model.selection_auto_scroll()
            } else {
                false
            };
            UpdateOutcome {
                effects: vec![],
                redraw: active || scrolled,
            }
        }
        Action::Agent(msg) => {
            // TS compaction_end → flushCompactionQueue / aborted 提示、
            // queueCompactionMessage → 状态提示，都在事件进入 pi-tui 前
            // 由宿主层处理（可能产生 effect / 额外系统消息）。
            let mut effects: Vec<Effect> = Vec::new();
            match msg {
                pi_tui::Msg::QueueCompactionMessage { text, follow_up } => {
                    app::update(
                        &mut state.model,
                        pi_tui::Msg::QueueCompactionMessage {
                            text: text.clone(),
                            follow_up,
                        },
                    );
                    // TS queueCompactionMessage：showStatus("Queued message
                    // for after compaction")（编辑器文本已由提交路径清空）。
                    state
                        .model
                        .push_message("system", "Queued message for after compaction");
                }
                pi_tui::Msg::CompactionEnd {
                    will_retry,
                    aborted,
                    manual,
                    error_message,
                } => {
                    let error_display = error_message.clone();
                    app::update(
                        &mut state.model,
                        pi_tui::Msg::CompactionEnd {
                            will_retry,
                            aborted,
                            manual,
                            error_message,
                        },
                    );
                    // TS compaction_end：aborted → "Compaction cancelled" /
                    // "Auto-compaction cancelled"；错误 → showError / 错误
                    // 文本进聊天区。全部以系统消息呈现（TS showStatus/
                    // showError 均为转录区 dim/muted 行）。
                    if aborted {
                        state.model.push_message(
                            "system",
                            if manual {
                                "Compaction cancelled"
                            } else {
                                "Auto-compaction cancelled"
                            },
                        );
                    } else if let Some(err) = error_display {
                        state.model.push_message("system", err);
                    }
                    // 压缩结束后 flush 排队消息（TS flushCompactionQueue；
                    // aborted 时同样 flush）。
                    if !state.model.compaction_queue.is_empty() {
                        let messages = std::mem::take(&mut state.model.compaction_queue);
                        effects.push(Effect::AgentCommand(AgentCmd::FlushCompactionQueue {
                            messages,
                            will_retry,
                        }));
                    }
                }
                pi_tui::Msg::RetryCountdown {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                    esc_aborts,
                } => {
                    // TS summarization_retry_scheduled：先 showError 再显示
                    // 倒计时（auto_retry_start 无 error_message）。
                    if let Some(err) = &error_message {
                        state.model.push_message("system", err.clone());
                    }
                    app::update(
                        &mut state.model,
                        pi_tui::Msg::RetryCountdown {
                            attempt,
                            max_attempts,
                            delay_ms,
                            error_message,
                            esc_aborts,
                        },
                    );
                }
                pi_tui::Msg::RetryEnd {
                    success,
                    attempt,
                    final_error,
                } => {
                    let error_display = final_error.clone();
                    app::update(
                        &mut state.model,
                        pi_tui::Msg::RetryEnd {
                            success,
                            attempt,
                            final_error,
                        },
                    );
                    // TS auto_retry_end：仅最终失败时 showError（成功则正常
                    // 显示响应）。
                    if !success {
                        state.model.push_message(
                            "system",
                            format!(
                                "Retry failed after {attempt} attempts: {}",
                                error_display.unwrap_or_else(|| "Unknown error".to_string())
                            ),
                        );
                    }
                }
                pi_tui::Msg::RetryAttemptStart | pi_tui::Msg::RetryLoopEnd => {
                    app::update(&mut state.model, msg);
                }
                msg => {
                    // Keep the commands produced by pi-tui (mouse-release
                    // `CopySelection`, `CopyLastMessage`, completion
                    // requests) — dropping them here would silently lose the
                    // copy-on-select clipboard write.
                    let cmds = app::update(&mut state.model, msg);
                    effects.extend(cmds.into_iter().filter_map(|cmd| match cmd {
                        pi_tui::Cmd::RequestCompletion(req) => Some(Effect::RequestCompletion(req)),
                        pi_tui::Cmd::CopyLastMessage => {
                            Some(Effect::AgentCommand(AgentCmd::CopyLastMessage))
                        }
                        pi_tui::Cmd::CopySelection(text) => {
                            Some(Effect::AgentCommand(AgentCmd::CopySelection(text)))
                        }
                        pi_tui::Cmd::Quit => None,
                    }));
                }
            }
            UpdateOutcome {
                effects,
                redraw: true,
            }
        }
        Action::Key(key) => {
            let mut effects = handle_key(state, key);
            // Ctrl+C 连按两次 → app.rs 返回 Cmd::Quit，这里置退出标志
            // （对齐 TS `handleCtrlC`）。Ctrl+D 的 app.exit 拦截已移除，
            // 见 DEVIATIONS.md。
            let mut quit = false;
            effects.extend(state.pending_cmds.drain(..).filter_map(|cmd| match cmd {
                pi_tui::Cmd::RequestCompletion(req) => Some(Effect::RequestCompletion(req)),
                // Ctrl+X（TS `app.message.copy`）→ 和 `/copy` 同一个 agent
                // 任务路径（读最后一条 assistant 消息 + 写系统剪贴板）。
                pi_tui::Cmd::CopyLastMessage => {
                    Some(Effect::AgentCommand(AgentCmd::CopyLastMessage))
                }
                pi_tui::Cmd::CopySelection(text) => {
                    Some(Effect::AgentCommand(AgentCmd::CopySelection(text)))
                }
                pi_tui::Cmd::Quit => {
                    quit = true;
                    None
                }
            }));
            if quit {
                state.quit = true;
            }
            UpdateOutcome {
                effects,
                redraw: true,
            }
        }
        Action::Ui(action) => {
            handle_ui_action(state, action);
            UpdateOutcome {
                effects: vec![],
                redraw: true,
            }
        }
    }
}

/// Handle an extension UI request: notifications become system messages,
/// dialogs become TUI overlays whose answer resolves the pending request.
fn handle_ui_action(state: &mut AppState, action: UiAction) {
    match action {
        UiAction::Notify(text) => {
            app::update(
                &mut state.model,
                pi_tui::Msg::NewMessage("system".into(), text),
            );
        }
        UiAction::SetStatus(status, message) => {
            app::update(
                &mut state.model,
                pi_tui::Msg::NewMessage("system".into(), format!("[{status}] {message}")),
            );
        }
        UiAction::SetEditorText(text) => {
            app::update(&mut state.model, pi_tui::Msg::SetEditorText(text));
        }
        UiAction::SetWidget {
            key,
            lines,
            below_editor,
        } => {
            app::update(
                &mut state.model,
                pi_tui::Msg::SetWidget {
                    key,
                    lines,
                    below_editor,
                },
            );
        }
        UiAction::SetWorkingMessage(message) => {
            app::update(&mut state.model, pi_tui::Msg::SetWorkingMessage(message));
        }
        UiAction::SetWorkingVisible(visible) => {
            app::update(&mut state.model, pi_tui::Msg::SetWorkingVisible(visible));
        }
        UiAction::OpenSelector(selector) => {
            open_selector(state, *selector);
        }
        UiAction::Confirm {
            title,
            message,
            reply,
        } => {
            if state.pending_ui.is_some() {
                let _ = reply.send(false);
                return;
            }
            state.pending_ui = Some(PendingUi::Confirm { reply });
            app::update(
                &mut state.model,
                pi_tui::Msg::ShowDialog(pi_tui::Dialog {
                    title,
                    message,
                    buttons: vec![
                        pi_tui::DialogButton {
                            label: "Confirm",
                            action: pi_tui::DialogAction::Confirm,
                        },
                        pi_tui::DialogButton {
                            label: "Cancel",
                            action: pi_tui::DialogAction::Cancel,
                        },
                    ],
                    selected: 0,
                }),
            );
        }
        UiAction::Select {
            title,
            options,
            reply,
        } => {
            if state.pending_ui.is_some() {
                let _ = reply.send(None);
                return;
            }
            state.pending_ui = Some(PendingUi::Select { reply });
            state.model.mode = pi_tui::AppMode::Select {
                list: pi_tui::SelectList::new(options).with_title(&title),
            };
        }
        UiAction::Input {
            title,
            initial,
            reply,
        } => {
            if state.pending_ui.is_some() {
                let _ = reply.send(None);
                return;
            }
            state.pending_ui = Some(PendingUi::Input { reply });
            state.model.mode = pi_tui::AppMode::Editor {
                editor: Box::new(pi_tui::Editor::new(&initial)),
                title,
            };
        }
        #[cfg(feature = "mcp")]
        UiAction::Mcp(event) => {
            if let Some(ui) = &mut state.mcp_ui {
                ui.on_event(event);
                state.model.mode = pi_tui::AppMode::Panel { panel: ui.panel() };
            }
        }
    }
}

/// Key dispatch — pure: mutates model/state and returns effects.
/// Mirrors the key handling from TS `interactive-mode.ts` (Ctrl+C abort with
/// double-press quit, Ctrl+L clear, Esc interrupt, Ctrl+P/T/B
/// commands, Enter submits, slash commands).
fn handle_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};

    // Modal overlays own the keyboard while visible (extension dialogs).
    if state.model.dialog.is_some() {
        return handle_dialog_key(state, key);
    }
    match &state.model.mode {
        pi_tui::AppMode::Select { .. } => return handle_select_key(state, key),
        pi_tui::AppMode::Editor { .. } => return handle_editor_key(state, key),
        pi_tui::AppMode::Secret { .. } => return handle_secret_key(state, key),
        pi_tui::AppMode::Panel { .. } => {
            if state.selector.is_some() {
                return handle_selector_key(state, key);
            }
            #[cfg(feature = "mcp")]
            return handle_mcp_panel_key(state, key);
            #[cfg(not(feature = "mcp"))]
            return vec![];
        }
        pi_tui::AppMode::Chat => {}
    }

    match key.code {
        // Ctrl+C: double press within the window quits; single press clears the
        // editor (TS `handleCtrlC` → `clearEditor()`). pi-rs additionally aborts
        // an in-flight run on the single press (TS aborts only via Esc; keeping
        // the abort is a documented superset, see DEVIATIONS.md).
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
            let now = Instant::now();
            let elapsed = now.duration_since(state.last_ctrl_c).as_millis() as u64;
            state.last_ctrl_c = now;
            if elapsed < DOUBLE_CTRL_C_WINDOW_MS {
                state.quit = true;
                return vec![];
            }
            state.model.input.clear();
            state.model.completer.deactivate();
            if state.model.is_streaming || !state.model.active_tools.is_empty() {
                // Immediate UI feedback; the agent event stream then closes
                // via Done → MessageEnd → StreamEnd.
                state.model.is_streaming = false;
                vec![Effect::Abort]
            } else {
                vec![]
            }
        }
        // Ctrl+L: TS `app.model.select` → open the searchable model selector.
        KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
            vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(None))]
        }
        // Ctrl+D 的 app.exit 拦截已移除（见 DEVIATIONS.md）：不退出，落
        // 到默认分支交给编辑器 readline 键位 delete-char-forward。
        // Ctrl+P: cycle model forward (TS app.model.cycleForward).
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            vec![Effect::AgentCommand(AgentCmd::CycleModel("next".into()))]
        }
        // Ctrl+Shift+P: cycle model backward (TS app.model.cycleBackward).
        KeyCode::Char('P') if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) => {
            vec![Effect::AgentCommand(AgentCmd::CycleModel(
                "previous".into(),
            ))]
        }
        KeyCode::Char('p') if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) => {
            vec![Effect::AgentCommand(AgentCmd::CycleModel(
                "previous".into(),
            ))]
        }
        // Shift+Tab: cycle thinking level (TS app.thinking.cycle).
        KeyCode::BackTab => vec![Effect::AgentCommand(AgentCmd::CycleThinkingLevel)],
        // Ctrl+T: toggle thinking block visibility + persist hideThinkingBlock
        // (TS app.thinking.toggle → toggleThinkingBlockVisibility).
        KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL => {
            let hidden = !state.model.hide_thinking;
            app::update(&mut state.model, pi_tui::Msg::SetHideThinking(hidden));
            state.model.push_message(
                "system",
                format!(
                    "Thinking blocks: {}",
                    if hidden { "hidden" } else { "visible" }
                ),
            );
            vec![Effect::AgentCommand(AgentCmd::SetHideThinkingBlock(hidden))]
        }
        // Ctrl+S: save current thinking level as default (TS
        // app.thinking.save). No-op without a known level.
        KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => state
            .model
            .thinking_level
            .clone()
            .map(|level| {
                vec![Effect::AgentCommand(AgentCmd::SetDefaultThinkingLevel(
                    level,
                ))]
            })
            .unwrap_or_default(),
        // NOTE: Ctrl+B is deliberately NOT bound here. TS binds cursorLeft to
        // ctrl+b and aborts bash with Esc, not Ctrl+B; intercepting it swallowed
        // middle-Ctrl+B (cursorLeft) as `AbortBash`.
        // Esc: TS `onEscape` (never quits — that's double Ctrl+C / /quit):
        // 1) compacting → abort compaction; 2) streaming/running → interrupt +
        // restore queued follow-ups; 3) bash running → abort bash; 4) empty editor
        // double-Esc → tree/fork picker (not ported, see DEVIATIONS) → no-op.
        KeyCode::Esc => {
            // 补全弹窗打开时 Esc 只关闭弹窗（app.rs Completer 语义），不
            // 触发 onEscape 链。
            if state.model.completer.visible {
                state.model.completer.deactivate();
                return vec![];
            }
            let now = Instant::now();
            let elapsed = now.duration_since(state.last_esc).as_millis() as u64;
            state.last_esc = now;
            // 自动重试退避中：TS auto_retry_start 把 onEscape 换成
            // abortRetry（优先于其他分支）。注意压缩/分支摘要的重试倒计时
            // （esc_aborts=false）不替换 onEscape —— Esc 仍走 abortCompaction。
            if state
                .model
                .retry_status
                .as_ref()
                .is_some_and(|r| r.esc_aborts)
            {
                return vec![Effect::AbortRetry];
            }
            if state.model.is_compacting {
                // 无锁中止压缩（压缩运行在持有 session 锁的任务里，命令通
                // 道中止会排在锁后面）。
                return vec![Effect::AbortCompaction];
            }
            if state.model.is_streaming || !state.model.active_tools.is_empty() {
                // Immediate UI feedback; the agent event stream then closes
                // via Done → MessageEnd → StreamEnd.
                state.model.is_streaming = false;
                // pending 区排队项随即从显示中移除（权威清空由
                // RestoreQueuedToEditor 里的 clear_all_queues 发出的
                // QueueUpdate 事件确认）。
                state.model.pending_steering.clear();
                state.model.pending_follow_up.clear();
                // 当前编辑器文本随 effect 带出，用于还原时与队列文本合并
                // （TS `[queuedText, currentText].join("\n\n")`）。
                let current = state.model.input.value().to_string();
                vec![Effect::AbortAndClearQueues(current)]
            } else if state
                .model
                .active_tools
                .iter()
                .any(|t| t.name == "bash" && matches!(t.state, pi_tui::app::ToolCallState::Running))
            {
                vec![Effect::AgentCommand(AgentCmd::AbortBash)]
            } else {
                // 空编辑器双击 Esc（500ms 内）：TS 默认 "tree" 选择器；本
                // port 未实现 → no-op（不退出、不清编辑器）。
                let _ = elapsed;
                vec![]
            }
        }
        // Enter: submit or pick the highlighted completion. Shift+Enter inserts a
        // newline; Alt+Enter queues a follow-up (TS `tui.input.newLine` /
        // `app.message.followUp`).
        KeyCode::Enter => {
            if key.modifiers == KeyModifiers::SHIFT {
                app::update(&mut state.model, pi_tui::Msg::InputNewline);
                return vec![];
            }
            if key.modifiers == KeyModifiers::ALT {
                return handle_follow_up_key(state);
            }
            if state.model.completer.visible {
                let trigger = state.model.completer.trigger;
                // 只应用"与当前输入一致"的新鲜结果（对齐 TS：Enter 应用的是
                // 当前文本对应的列表；过期/空结果视为无补全，按普通输入提交）。
                if state.model.completer.has_fresh_results() {
                    // 对齐 TS applyCompletion：替换整段前缀（slash 命令补全后
                    // 加空格；`@` 文件目录不加空格、文件加空格；参数不加）。
                    if let Some((new_value, new_cursor)) =
                        state
                            .model
                            .completer
                            .apply_selected(pi_tui::components::CompletionInput {
                                value: state.model.input.value(),
                                cursor_byte: state.model.input.cursor_pos(),
                            })
                    {
                        // 保留粘贴表：新文本由当前文本派生、仍含其 marker；
                        // 用 `set_value` 会清表，导致之后提交的是 marker 原文
                        // （对齐 TS `applyCompletion` 直接改 lines 的语义）。
                        state
                            .model
                            .input
                            .set_value_preserving_pastes_with_cursor(&new_value, new_cursor);
                    }
                    state.model.completer.deactivate();
                    // 对齐 TS：仅 `/` 补全应用后继续走（提交执行命令）；
                    // `@`/文件补全应用后停留编辑，不提交消息。
                    if trigger != Some(pi_tui::components::CompletionTrigger::Slash) {
                        return vec![];
                    }
                } else {
                    // 过期/空结果：视为没有补全，正常提交当前输入。
                    state.model.completer.deactivate();
                }
            }
            let text = state.model.input.expanded_value();
            if text.is_empty() {
                return vec![];
            }
            submit_input(state, text, false)
        }
        // Alt+Up：TS `app.message.dequeue`（handleDequeue →
        // restoreQueuedMessagesToEditor）——取回全部排队消息合并进编辑器。
        KeyCode::Up if key.modifiers == KeyModifiers::ALT && !state.model.completer.visible => {
            // TS getAllQueuedMessages 顺序：session steering + compaction
            // steer，然后 session follow-up + compaction follow-up。
            let mut queued: Vec<String> = state.model.pending_steering.clone();
            queued.extend(
                state
                    .model
                    .compaction_queue
                    .iter()
                    .filter(|(_, follow_up)| !*follow_up)
                    .map(|(text, _)| text.clone()),
            );
            queued.extend(state.model.pending_follow_up.clone());
            queued.extend(
                state
                    .model
                    .compaction_queue
                    .iter()
                    .filter(|(_, follow_up)| *follow_up)
                    .map(|(text, _)| text.clone()),
            );
            let count = queued.len();
            let current = state.model.input.value().to_string();
            // TS clearAllQueues：清掉 TUI 层队列镜像；会话层队列由
            // ClearAgentQueues 同步清空（随后的 QueueUpdate 事件把 pending
            // 显示归零）。
            state.model.pending_steering.clear();
            state.model.pending_follow_up.clear();
            state.model.compaction_queue.clear();
            if count == 0 {
                // TS handleDequeue：showStatus("No queued messages to restore")。
                state
                    .model
                    .push_message("system", "No queued messages to restore");
                return vec![];
            }
            // TS restoreQueuedMessagesToEditor：`[queuedText,
            // currentText].filter(trim).join("\n\n")`。
            let mut parts: Vec<String> = queued
                .into_iter()
                .filter(|t| !t.trim().is_empty())
                .collect();
            if !current.trim().is_empty() {
                parts.push(current);
            }
            let combined = parts.join("\n\n");
            app::update(&mut state.model, pi_tui::Msg::SetEditorText(combined));
            state.model.push_message(
                "system",
                format!(
                    "Restored {count} queued message{plural} to editor",
                    plural = if count > 1 { "s" } else { "" }
                ),
            );
            vec![Effect::ClearAgentQueues]
        }
        // v0.87.1 `tui.input.newLine` includes Ctrl+J; the readline keymap
        // would otherwise swallow it.
        KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => {
            app::update(&mut state.model, pi_tui::Msg::InputNewline);
            vec![]
        }
        _ => {
            let cmds = app::update(&mut state.model, pi_tui::Msg::Key(key));
            state.pending_cmds.extend(cmds);
            vec![]
        }
    }
}

/// 提交路径（TS `handleSubmit` 尾部 + `handleFollowUp` 的 isStreaming/
/// isCompacting 分支）：
/// - 压缩中 → 入 TUI 层 compaction 队列（压缩结束 flush，TS
///   `queueCompactionMessage`；扩展命令已由 slash_command 提前路由立即
///   执行）；
/// - streaming → 按键时刻直接入队：steering（Enter）或 follow-up
///   （Alt+Enter），对齐 TS `prompt(text, { streamingBehavior })` ——
///   经 `Effect::QueueSteer/QueueFollowUp` 绕过 session 锁（命令任务在
///   整个 run 期间持有锁，经通道会排到 run 结束后，判定与 pending 显示
///   都会失效）；
/// - 空闲 → 新 run。
///
/// 输入框总是清空；用户气泡不由提交路径直接绘制——bridge 把 agent 的
/// `MessageStart(User)` 转成聊天区消息（TS `message_start` 语义：排队中
/// 的消息只出现在 pending 区，被消费后才进转录）。
fn submit_message(state: &mut AppState, text: String, follow_up: bool) -> Vec<Effect> {
    state.model.input.clear();
    if state.model.is_compacting {
        // TS queueCompactionMessage：入 compaction 队列 + 状态提示
        // （压缩结束后 CompactionEnd → flushCompactionQueue 投递）。
        state.model.compaction_queue.push((text, follow_up));
        state
            .model
            .push_message("system", "Queued message for after compaction");
        return vec![];
    }
    if state.model.is_streaming {
        // TS：排队中的消息只进 pending 区（TS updatePendingMessagesDisplay），
        // 镜像与 agent 队列入队由 effect 完成。
        if follow_up {
            state.model.pending_follow_up.push(text.clone());
            return vec![Effect::QueueFollowUp(text)];
        }
        state.model.pending_steering.push(text.clone());
        return vec![Effect::QueueSteer(text)];
    }
    state.model.is_streaming = true;
    vec![Effect::AgentCommand(AgentCmd::SendMessage(text))]
}

/// TS `isExtensionCommand`（按键时刻判定，使用启动时的命令快照）：压缩/
/// streaming 中扩展命令必须立即执行，而命令任务在 run 期间不可达。
fn is_ext_command_snapshot(state: &AppState, text: &str) -> bool {
    if !text.starts_with('/') {
        return false;
    }
    let name = match text.find(' ') {
        Some(idx) => &text[1..idx],
        None => &text[1..],
    };
    state.ext_commands.iter().any(|c| c == name)
}

/// Enter 尾部提交路径：slash 命令路由（builtins/扩展命令在 streaming/
/// 压缩中同样立即执行，对齐 TS onSubmit 顺序）+ 普通消息。
fn submit_input(state: &mut AppState, text: String, from_follow_up: bool) -> Vec<Effect> {
    if text.starts_with('/') {
        return slash_command(state, &text);
    }
    submit_message(state, text, from_follow_up)
}

/// Alt+Enter（TS `handleFollowUp` / `app.message.followUp`）：
/// - 压缩中：入 compaction 队列（followUp 模式）；扩展命令立即执行
/// - streaming：排 follow-up 队列（等当前 run 结束后再作为新 prompt）
/// - 空闲：等同 Enter（完整提交路径，含命令路由）。
fn handle_follow_up_key(state: &mut AppState) -> Vec<Effect> {
    // TS getExpandedText：粘贴 marker 展开（不做补全应用）。
    let text = state.model.input.expanded_value();
    let text = text.trim().to_string();
    if text.is_empty() {
        return vec![];
    }
    if state.model.is_compacting || state.model.is_streaming {
        // TS handleFollowUp → session.prompt(followUp)：prompt 先执行扩展
        // 命令再判 streaming —— 扩展命令立即执行；其余（含内建/未知命令
        // 文本）排队。
        if is_ext_command_snapshot(state, &text) {
            return slash_command(state, &text);
        }
        return submit_message(state, text, true);
    }
    // TS：空闲时 `this.editor.onSubmit(text)`。
    submit_input(state, text, true)
}

/// Resolve the pending extension dialog with a string answer (select/input).
fn resolve_pending_ui_text(state: &mut AppState, value: Option<String>) {
    if let Some(pending) = state.pending_ui.take() {
        match pending {
            PendingUi::Select { reply } => {
                let _ = reply.send(value);
            }
            PendingUi::Input { reply } => {
                let _ = reply.send(value);
            }
            PendingUi::Confirm { .. } => {}
            // `/login` owns its own resolution (reads `AppMode::Secret`).
            PendingUi::LoginApiKey { .. } => {}
        }
    }
}

/// Resolve the pending extension dialog with a boolean answer (confirm).
fn resolve_pending_ui_bool(state: &mut AppState, value: bool) {
    if let Some(pending) = state.pending_ui.take() {
        match pending {
            PendingUi::Confirm { reply } => {
                let _ = reply.send(value);
            }
            PendingUi::Select { .. } | PendingUi::Input { .. } => {}
            // `/login` owns its own resolution.
            PendingUi::LoginApiKey { .. } => {}
        }
    }
}

/// Keys while an extension confirm dialog is visible.
fn handle_dialog_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::KeyCode;
    match key.code {
        KeyCode::Tab | KeyCode::Right => {
            app::update(&mut state.model, pi_tui::Msg::DialogNext);
        }
        KeyCode::Left => {
            app::update(&mut state.model, pi_tui::Msg::DialogPrev);
        }
        KeyCode::Enter => {
            let confirmed = state
                .model
                .dialog
                .as_ref()
                .and_then(|d| d.buttons.get(d.selected))
                .is_some_and(|b| {
                    matches!(
                        b.action,
                        pi_tui::DialogAction::Confirm | pi_tui::DialogAction::ConfirmAlways
                    )
                });
            app::update(&mut state.model, pi_tui::Msg::DialogConfirm);
            resolve_pending_ui_bool(state, confirmed);
        }
        KeyCode::Esc => {
            app::update(&mut state.model, pi_tui::Msg::DismissDialog);
            resolve_pending_ui_bool(state, false);
        }
        _ => {}
    }
    vec![]
}

// ============================================================================
// Built-in interactive selectors (model / thinking / theme / settings / session)
// ============================================================================

fn sync_selector_panel(state: &mut AppState) {
    if let Some(selector) = &state.selector {
        state.model.mode = pi_tui::AppMode::Panel {
            panel: selector.panel(),
        };
    }
}

fn open_selector(state: &mut AppState, selector: SelectorState) {
    state.selector = Some(selector);
    sync_selector_panel(state);
}

fn close_selector(state: &mut AppState) {
    state.selector = None;
    state.model.mode = pi_tui::AppMode::Chat;
}

fn apply_theme_name(state: &mut AppState, name: &str) {
    let theme = if name == "light" {
        pi_tui::Theme::light()
    } else {
        pi_tui::Theme::default()
    };
    if state.model.theme.name != theme.name {
        app::update(&mut state.model, pi_tui::Msg::SetTheme(theme));
    }
}

/// Preview the highlighted theme while moving through the theme selector
/// (TS `onThemePreview`).
fn preview_selector_theme(state: &mut AppState) {
    if let Some(name) = state
        .selector
        .as_ref()
        .and_then(SelectorState::highlighted_theme)
    {
        apply_theme_name(state, &name);
    }
}

/// Cancel the active selector; the theme selector restores the original theme
/// (TS ThemeSubmenu cancel restores the pre-open setting).
fn cancel_selector(state: &mut AppState) {
    let original = state
        .selector
        .as_ref()
        .and_then(SelectorState::theme_original);
    if let Some(name) = original {
        apply_theme_name(state, &name);
    }
    close_selector(state);
}

/// Activate the highlighted selector row (Enter).
fn activate_selector(state: &mut AppState) -> Vec<Effect> {
    let Some(selector) = state.selector.as_ref() else {
        return vec![];
    };
    let kind = selector.kind.clone();
    let item = selector.selected_item().cloned();
    match kind {
        selectors::SelectorKind::Model { .. } => {
            let Some(item) = item else {
                return vec![];
            };
            close_selector(state);
            if let Some((provider, id)) = item.value.split_once('/') {
                vec![Effect::AgentCommand(AgentCmd::SetModel(
                    provider.to_string(),
                    id.to_string(),
                ))]
            } else {
                vec![]
            }
        }
        selectors::SelectorKind::Thinking => {
            let Some(item) = item else {
                return vec![];
            };
            close_selector(state);
            vec![Effect::AgentCommand(AgentCmd::SetThinkingLevel(item.value))]
        }
        selectors::SelectorKind::Theme { .. } => {
            let Some(item) = item else {
                return vec![];
            };
            apply_theme_name(state, &item.value);
            close_selector(state);
            vec![Effect::AgentCommand(AgentCmd::SetThemeSetting(item.value))]
        }
        selectors::SelectorKind::Settings => {
            // Enter cycles the selected setting forward (SettingsList).
            let next = state
                .selector
                .as_mut()
                .and_then(|selector| selector.cycle_setting(1));
            sync_selector_panel(state);
            next.map(|(id, value)| Effect::AgentCommand(AgentCmd::UpdateSetting { id, value }))
                .into_iter()
                .collect()
        }
        selectors::SelectorKind::Session => {
            let Some(item) = item else {
                return vec![];
            };
            close_selector(state);
            vec![Effect::AgentCommand(AgentCmd::ResumeList(Some(item.value)))]
        }
    }
}

/// Ctrl+S in model/thinking selectors: select and persist as default.
fn activate_selector_default(state: &mut AppState) -> Vec<Effect> {
    let Some(selector) = state.selector.as_ref() else {
        return vec![];
    };
    let kind = selector.kind.clone();
    let item = selector.selected_item().cloned();
    let Some(item) = item else {
        return vec![];
    };
    match kind {
        selectors::SelectorKind::Model { .. } => {
            close_selector(state);
            if let Some((provider, id)) = item.value.split_once('/') {
                vec![Effect::AgentCommand(AgentCmd::SetDefaultModel(
                    provider.to_string(),
                    id.to_string(),
                ))]
            } else {
                vec![]
            }
        }
        selectors::SelectorKind::Thinking => {
            close_selector(state);
            vec![Effect::AgentCommand(AgentCmd::SetDefaultThinkingLevel(
                item.value,
            ))]
        }
        _ => vec![],
    }
}

/// Keys while a built-in selector panel is open.
fn handle_selector_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};
    if key.kind != crossterm::event::KeyEventKind::Press {
        return vec![];
    }
    match key.code {
        KeyCode::Esc => {
            cancel_selector(state);
            vec![]
        }
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
            cancel_selector(state);
            vec![]
        }
        KeyCode::Up => {
            if let Some(selector) = state.selector.as_mut() {
                selector.move_selection(-1);
            }
            preview_selector_theme(state);
            sync_selector_panel(state);
            vec![]
        }
        KeyCode::Down => {
            if let Some(selector) = state.selector.as_mut() {
                selector.move_selection(1);
            }
            preview_selector_theme(state);
            sync_selector_panel(state);
            vec![]
        }
        KeyCode::Enter => activate_selector(state),
        KeyCode::Left | KeyCode::Right => {
            let delta = if key.code == KeyCode::Left { -1 } else { 1 };
            let next = state
                .selector
                .as_mut()
                .and_then(|selector| selector.cycle_setting(delta));
            sync_selector_panel(state);
            next.map(|(id, value)| Effect::AgentCommand(AgentCmd::UpdateSetting { id, value }))
                .into_iter()
                .collect()
        }
        KeyCode::Backspace => {
            if let Some(selector) = state.selector.as_mut() {
                selector.backspace();
            }
            sync_selector_panel(state);
            vec![]
        }
        KeyCode::Tab => {
            if let Some(selector) = state.selector.as_mut() {
                selector.toggle_model_scope();
            }
            sync_selector_panel(state);
            vec![]
        }
        KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
            activate_selector_default(state)
        }
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            if let Some(selector) = state.selector.as_mut() {
                selector.push_char(c);
            }
            sync_selector_panel(state);
            vec![]
        }
        _ => vec![],
    }
}

/// Keys while an extension select dialog is visible.
fn handle_select_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::KeyCode;
    match key.code {
        KeyCode::Up
        | KeyCode::Down
        | KeyCode::Char('j')
        | KeyCode::Char('k')
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown => {
            if let pi_tui::AppMode::Select { list } = &mut state.model.mode {
                list.handle_key(&key);
            }
        }
        KeyCode::Enter => {
            let selected = if let pi_tui::AppMode::Select { list } = &state.model.mode {
                list.selected_item().map(ToString::to_string)
            } else {
                None
            };
            app::update(&mut state.model, pi_tui::Msg::ExitSelect);
            resolve_pending_ui_text(state, selected);
        }
        KeyCode::Esc => {
            app::update(&mut state.model, pi_tui::Msg::ExitSelect);
            resolve_pending_ui_text(state, None);
        }
        _ => {}
    }
    vec![]
}

/// Keys while the extension input dialog (editor) is visible:
/// Ctrl+S submits, Esc cancels, everything else edits.
fn handle_editor_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};
    // 提交/取消抽成局部闭包，避免在两个分支里重复读编辑器文本。
    fn submit(state: &mut AppState) {
        let text = if let pi_tui::AppMode::Editor { editor, .. } = &state.model.mode {
            editor.text()
        } else {
            String::new()
        };
        app::update(&mut state.model, pi_tui::Msg::EditorDone(String::new()));
        resolve_pending_ui_text(state, Some(text));
    }
    fn cancel(state: &mut AppState) {
        app::update(&mut state.model, pi_tui::Msg::EditorDone(String::new()));
        resolve_pending_ui_text(state, None);
    }
    match key.code {
        // TS `ExtensionEditorComponent` / input dialog: Enter submits,
        // Shift+Enter inserts a newline, Esc or Ctrl+C cancels. Ctrl+S stays
        // as an extra submit key (already documented in the editor footer).
        KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
            submit(state);
            return vec![];
        }
        KeyCode::Enter => {
            let plain = crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            if let pi_tui::AppMode::Editor { editor, .. } = &mut state.model.mode {
                editor.handle_key(&plain);
            }
            return vec![];
        }
        KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
            submit(state);
        }
        KeyCode::Esc => {
            cancel(state);
        }
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
            cancel(state);
        }
        _ => {
            if let pi_tui::AppMode::Editor { editor, .. } = &mut state.model.mode {
                editor.handle_key(&key);
            }
        }
    }
    vec![]
}

/// Keys while the masked `/login` API-key input is visible: Enter submits,
/// Esc cancels, Backspace edits. The value lives in `AppMode::Secret`.
fn handle_secret_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};
    match key.code {
        KeyCode::Enter => {
            let value = if let pi_tui::AppMode::Secret { value, .. } = &state.model.mode {
                value.clone()
            } else {
                String::new()
            };
            let provider = match state.pending_ui.take() {
                Some(PendingUi::LoginApiKey { provider }) => provider,
                other => {
                    state.pending_ui = other;
                    return vec![];
                }
            };
            app::update(&mut state.model, pi_tui::Msg::SecretInputDone);
            if value.trim().is_empty() {
                state
                    .model
                    .push_message("system", "Login cancelled: no API key entered.");
                return vec![];
            }
            vec![Effect::AgentCommand(AgentCmd::LoginApiKey {
                provider,
                key: value,
            })]
        }
        KeyCode::Esc => {
            state.pending_ui = None;
            app::update(&mut state.model, pi_tui::Msg::SecretInputDone);
            state.model.push_message("system", "Login cancelled.");
            vec![]
        }
        KeyCode::Backspace => {
            if let pi_tui::AppMode::Secret { value, .. } = &mut state.model.mode {
                value.pop();
            }
            vec![]
        }
        // Ctrl+V: paste from the system clipboard (same as the chat input).
        KeyCode::Char('v') if key.modifiers == KeyModifiers::CONTROL => {
            if let Some(text) = pi_tui::clipboard::read_clipboard_text() {
                if let pi_tui::AppMode::Secret { value, .. } = &mut state.model.mode {
                    value.push_str(&pi_tui::app::normalize_secret_paste(&text));
                }
            }
            vec![]
        }
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            if let pi_tui::AppMode::Secret { value, .. } = &mut state.model.mode {
                value.push(c);
            }
            vec![]
        }
        _ => vec![],
    }
}

/// Slash-command handling (pure, mirrors `interactive-mode.ts`).
fn slash_command(state: &mut AppState, text: &str) -> Vec<Effect> {
    // Slash commands consume the input (matching the original: the prompt is
    // cleared once a command is dispatched).
    state.model.input.clear();
    let parts: Vec<&str> = text.splitn(2, ' ').collect();
    let command = parts[0];
    let args = parts.get(1).copied().unwrap_or("");

    let system = |state: &mut AppState, msg: String| {
        state.model.push_message("system", msg);
    };

    match command {
        "/new" => {
            // `/new`: drop the pending/compaction queues now; the transcript is
            // cleared by the command path **after** the swap succeeds, so an
            // extension vetoing `session_before_switch` leaves the current
            // transcript intact (TS `handleClearCommand` returns early on
            // `result.cancelled` and never touches the chat container).
            state.model.pending_steering.clear();
            state.model.pending_follow_up.clear();
            state.model.compaction_queue.clear();
            state.model.is_compacting = false;
            state.model.is_streaming = false;
            let parent = if args.is_empty() {
                None
            } else {
                Some(args.to_string())
            };
            vec![Effect::AgentCommand(AgentCmd::NewSession(parent))]
        }
        "/name" => {
            if !args.is_empty() {
                system(state, format!("Session name set to: {args}"));
                vec![Effect::AgentCommand(AgentCmd::SetSessionName(
                    args.to_string(),
                ))]
            } else {
                vec![]
            }
        }
        "/model" => {
            let search = args.trim();
            if search.is_empty() {
                vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(None))]
            } else {
                // TS `handleModelCommand(searchTerm)`: exact match switches
                // immediately, otherwise the selector opens prefilled with
                // the search term.
                vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(Some(
                    search.to_string(),
                )))]
            }
        }
        "/thinking" => {
            let level = args.trim().to_lowercase();
            if level.is_empty() {
                vec![Effect::AgentCommand(AgentCmd::OpenThinkingSelector(None))]
            } else {
                vec![Effect::AgentCommand(AgentCmd::OpenThinkingSelector(Some(
                    level,
                )))]
            }
        }
        "/export" => {
            let path = if args.trim().is_empty() {
                None
            } else {
                Some(args.trim().to_string())
            };
            vec![Effect::AgentCommand(AgentCmd::ExportSession(path))]
        }
        // Recognized commands that this build does not implement yet must not
        // be sent to the model as ordinary user text (v0.87.1 handles them in
        // interactive-mode.ts).
        "/settings" => vec![Effect::AgentCommand(AgentCmd::OpenSettingsSelector)],
        "/resume" => {
            if args.trim().is_empty() {
                vec![Effect::AgentCommand(AgentCmd::OpenSessionSelector)]
            } else {
                vec![Effect::AgentCommand(AgentCmd::ResumeList(Some(
                    args.trim().to_string(),
                )))]
            }
        }
        "/import" => {
            if args.trim().is_empty() {
                system(state, "Usage: /import <path.jsonl>".into());
                vec![]
            } else {
                vec![Effect::AgentCommand(AgentCmd::ImportSession(
                    args.trim().to_string(),
                ))]
            }
        }
        "/debug" => vec![Effect::AgentCommand(AgentCmd::DebugInfo)],
        "/session" => vec![Effect::AgentCommand(AgentCmd::SessionStatus)],
        "/theme" => {
            // `/theme` without args opens the interactive theme selector
            // (TS ThemeSelectorComponent); `/theme dark|light` (or a prefix)
            // switches immediately and persists the setting.
            let arg = args.trim().to_lowercase();
            if arg.is_empty() {
                return vec![Effect::AgentCommand(AgentCmd::OpenThemeSelector {
                    current: state.model.theme.name.to_string(),
                })];
            }
            let selected = if "dark".starts_with(&arg) {
                Some("dark")
            } else if "light".starts_with(&arg) {
                Some("light")
            } else {
                None
            };
            match selected {
                Some(name) => {
                    apply_theme_name(state, name);
                    system(state, format!("Theme switched to {name}"));
                    vec![Effect::AgentCommand(AgentCmd::SetThemeSetting(
                        name.to_string(),
                    ))]
                }
                None => {
                    system(
                        state,
                        format!("Unknown theme '{args}'. Usage: /theme [dark|light]"),
                    );
                    vec![]
                }
            }
        }
        "/compact" => {
            // TS handleCompactCommand：错误/结果经 CompactionEnd 事件回显
            //（TUI 显示 + flush 队列）；先 abort 在飞 run（TS compact() 同
            // 款），压缩任务在 run 结束后执行。
            let instructions = {
                // TS `text.slice(9).trim()`: trim the custom focus; an empty
                // (or whitespace-only) value means "no custom instructions".
                let trimmed = args.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            };
            vec![Effect::Compact { instructions }]
        }
        "/help" => {
            let mut help = "Commands: /new, /name <name>, /model [search], /thinking [level], /settings, /resume [id], /compact [instructions], /theme [dark|light], /login <provider>, /logout [provider], /help, /quit".to_string();
            if !state.ext_commands.is_empty() {
                help.push_str(&format!("\nExtension: /{}", state.ext_commands.join(", /")));
            }
            if !state.skill_commands.is_empty() {
                help.push_str(&format!("\nSkills: /{}", state.skill_commands.join(", /")));
            }
            system(state, help);
            vec![]
        }
        "/reload" => {
            system(
                state,
                "Reloading settings, extensions, skills, prompts, and context files...".into(),
            );
            vec![Effect::AgentCommand(AgentCmd::ReloadExtensions)]
        }
        "/copy" => {
            // 复制在 agent 任务里执行（需要 session 读最后一条 assistant
            // 消息），结果经 result_tx 回显状态（对齐 TS `handleCopyCommand`：
            // 成功/失败/空消息三态提示，无中间状态）。
            vec![Effect::AgentCommand(AgentCmd::CopyLastMessage)]
        }
        "/login" => login_command(state, args),
        #[cfg(feature = "mcp")]
        "/mcp" => open_mcp_manager(state, args),
        "/logout" => logout_command(args),
        "/quit" | "/exit" => {
            state.quit = true;
            vec![]
        }
        _ => {
            // Extension-registered slash commands: route to the extension
            // executor when the name matches; unknown commands fall through
            // to a regular message (matching the original behavior).
            let cmd_name = &command[1..];
            if state.ext_commands.iter().any(|c| c == cmd_name) {
                system(state, format!("Running extension command: /{cmd_name}"));
                vec![Effect::AgentCommand(AgentCmd::ExtensionCommand(
                    cmd_name.to_string(),
                    args.to_string(),
                ))]
            } else {
                // Unknown command → sent as a regular message (TS
                // onSubmit tail). Queued per streaming/compaction state,
                // matching the TS prompt(steer) routing.
                submit_message(state, text.to_string(), false)
            }
        }
    }
}

/// `/mcp` — open the MCP manager panel.
#[cfg(feature = "mcp")]
fn open_mcp_manager(state: &mut AppState, args: &str) -> Vec<Effect> {
    if state.mcp_ui.is_some() {
        return vec![];
    }
    let Some(ui_tx) = state.ui_tx.clone() else {
        return vec![];
    };
    let cwd = state.model.cwd.clone();
    let agent_dir = crate::config::get_agent_dir().to_string_lossy().to_string();
    let mut ui = mcp_ui::McpUiState::new(cwd, agent_dir, ui_tx.clone());
    state.model.mode = pi_tui::AppMode::Panel { panel: ui.panel() };
    ui.dispatch_action(args, &ui_tx);
    state.model.mode = pi_tui::AppMode::Panel { panel: ui.panel() };
    state.mcp_ui = Some(ui);
    vec![]
}

#[cfg(feature = "mcp")]
fn handle_mcp_panel_key(state: &mut AppState, key: crossterm::event::KeyEvent) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};
    if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
        close_mcp_manager(state);
        return vec![];
    }
    let Some(ui_tx) = state.ui_tx.clone() else {
        close_mcp_manager(state);
        return vec![];
    };
    let result = state.mcp_ui.as_mut().map(|ui| ui.handle_key(key, &ui_tx));
    match result {
        Some(mcp_ui::McpKeyResult::Redraw) => {
            if let Some(ui) = &state.mcp_ui {
                state.model.mode = pi_tui::AppMode::Panel { panel: ui.panel() };
            }
        }
        Some(mcp_ui::McpKeyResult::Close) => close_mcp_manager(state),
        _ => {}
    }
    vec![]
}

#[cfg(feature = "mcp")]
fn close_mcp_manager(state: &mut AppState) {
    if let Some(ui) = state.mcp_ui.take() {
        tokio::spawn(async move {
            ui.close().await;
        });
    }
    state.model.mode = pi_tui::AppMode::Chat;
}

/// `/login [provider]` — start provider authentication (match TS
/// `handleLoginCommand`). pi-rs has no OAuth login flow, so this implements the
/// API-key path (prompt for a secret, persist it in auth.json). The provider
/// selector is argument-based (no interactive picker — see DEVIATIONS.md).
fn login_command(state: &mut AppState, args: &str) -> Vec<Effect> {
    let provider_ref = args.trim();

    if provider_ref.is_empty() {
        let list = available_login_providers(state);
        let msg = if list.is_empty() {
            "Usage: /login <provider>".to_string()
        } else {
            format!("Usage: /login <provider>\nAvailable providers: {list}")
        };
        state.model.push_message("system", msg);
        return vec![];
    }

    let lower = provider_ref.to_lowercase();
    let found = state
        .login_providers
        .iter()
        .find(|(id, name)| {
            id.to_lowercase() == lower || (!name.is_empty() && name.to_lowercase() == lower)
        })
        .cloned();
    let Some((provider, name)) = found else {
        let list = available_login_providers(state);
        state.model.push_message(
            "system",
            format!("Unknown provider \"{provider_ref}\". Available providers: {list}"),
        );
        return vec![];
    };

    let display = if name.is_empty() {
        provider.clone()
    } else {
        name
    };
    let label = provider_api_key_label(&provider, &display);
    state.pending_ui = Some(PendingUi::LoginApiKey {
        provider: provider.clone(),
    });
    // Match the original `LoginDialogComponent`: title `Login to {provider}`,
    // prompt `Enter {auth name}` (the provider's api-key auth name).
    app::update(
        &mut state.model,
        pi_tui::Msg::OpenSecretInput(format!("Login to {display}"), format!("Enter {label}")),
    );
    vec![]
}

/// The provider's api-key auth name (match the original `ApiKeyAuth.name`,
/// e.g. `"Anthropic API key"`, `"GitHub Copilot token"`).
fn provider_api_key_label(provider: &str, display: &str) -> String {
    let label = match provider {
        "ant-ling" => "Ant Ling API key",
        "anthropic" => "Anthropic API key",
        "amazon-bedrock" => "Bedrock API key or AWS credentials",
        "azure-openai-responses" => "Azure OpenAI API key",
        "baseten" => "Baseten API key",
        "cerebras" => "Cerebras API key",
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => "Cloudflare API key",
        "deepseek" => "DeepSeek API key",
        "fireworks" => "Fireworks API key",
        "github-copilot" => "GitHub Copilot token",
        "google" => "Gemini API key",
        "google-vertex" => "Google Cloud API key",
        "groq" => "Groq API key",
        "huggingface" => "Hugging Face token",
        "kimi-coding" => "Kimi API key",
        "minimax" => "MiniMax API key",
        "minimax-cn" => "MiniMax CN API key",
        "mistral" => "Mistral API key",
        "moonshotai" | "moonshotai-cn" => "Moonshot AI API key",
        "nvidia" => "NVIDIA API key",
        "openai" => "OpenAI API key",
        "opencode" | "opencode-go" => "OpenCode API key",
        "openrouter" => "OpenRouter API key",
        "qwen-token-plan" => "Qwen Token Plan API key",
        "qwen-token-plan-cn" => "Qwen Token Plan CN API key",
        "qwen-token-plan-individual" => "Qwen Token Plan Individual API key",
        "radius" => "Radius API key",
        "together" => "Together API key",
        "vercel-ai-gateway" => "Vercel AI Gateway API key",
        "xai" => "xAI API key",
        "xiaomi" => "Xiaomi API key",
        "xiaomi-token-plan-ams" => "Xiaomi Token Plan AMS API key",
        "xiaomi-token-plan-cn" => "Xiaomi Token Plan CN API key",
        "xiaomi-token-plan-sgp" => "Xiaomi Token Plan SGP API key",
        "zai" => "Z.AI API key",
        "zai-coding-cn" => "Z.AI Coding CN API key",
        _ => return format!("{display} API key"),
    };
    label.to_string()
}

/// `id (Name)` list used by `/login` for its usage / unknown-provider hints.
fn available_login_providers(state: &AppState) -> String {
    state
        .login_providers
        .iter()
        .map(|(id, name)| {
            if name.is_empty() || name == id {
                id.clone()
            } else {
                format!("{id} ({name})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `/logout [provider]` — remove credentials stored by `/login` (match TS
/// `/logout` → `showOAuthSelector("logout")`). The removal itself runs in the
/// agent task (it owns the session and auth path); an empty provider lists
/// stored credentials.
fn logout_command(args: &str) -> Vec<Effect> {
    vec![Effect::AgentCommand(AgentCmd::LogoutProvider {
        provider: args.trim().to_lowercase(),
    })]
}

/// Providers offered by `/login`: every known built-in provider (match TS
/// `getLoginProviderOptions`, which iterates the registered provider set, not
/// just providers with a populated model catalog) plus any extra provider seen
/// in the registry (models.json / remote catalog). Sorted by id.
fn login_providers_for(
    registry: &crate::core::model_registry::ModelRegistry,
) -> Vec<(String, String)> {
    let mut map: std::collections::BTreeMap<String, String> =
        crate::core::provider_display_names::BUILT_IN_PROVIDER_DISPLAY_NAMES
            .iter()
            .map(|(id, name)| ((*id).to_string(), (*name).to_string()))
            .collect();
    for id in registry.get_providers() {
        map.entry(id.clone())
            .or_insert_with(|| get_provider_display_name(&id).unwrap_or("").to_string());
    }
    map.into_iter().collect()
}

// ============================================================================
// effects executor (grok `app/effects.rs`)
// ============================================================================

/// Lock-free queue mirror handles（与 session 镜像共享同一 Arc）：按键时刻
/// 的排队必须绕过 session 锁（命令任务整个 run 期间持有锁），同时保持
/// 消费匹配与 QueueUpdate 事件准确。
#[derive(Clone)]
struct QueueMirrors {
    steering: Arc<std::sync::Mutex<Vec<String>>>,
    follow_up: Arc<std::sync::Mutex<Vec<String>>>,
}

// ============================================================================
// 补全（对齐 TS completion：命令 fuzzy / 命令参数 / `@` 文件走查）
// ============================================================================

/// 补全所需的不变数据快照：命令列表（含参数补全回调）+ cwd。
/// 命令列表用 `RwLock` 包裹，`/reload` 重新发现 skills/prompts 后可原地替换，
/// 无需重建共享 Arc。
struct CompletionSources {
    commands: std::sync::RwLock<Vec<pi_tui::CompletionCommand>>,
    cwd: String,
}

/// Live `/model` completion snapshot (TS `modelRuntime.getAvailableSnapshot()`):
/// shared with the agent task, which refreshes it after auth/model commands so
/// `/login` immediately makes the provider's models completable.
type CompletionModelSnapshot = Arc<std::sync::RwLock<Vec<pi_agent_core::pi_ai_types::Model>>>;

/// Models offered by `/model` completion (match TS
/// `modelCommand.getArgumentCompletions`: scoped models if any, else the
/// available snapshot of auth-configured providers).
fn completion_models(session: &AgentSession) -> Vec<pi_agent_core::pi_ai_types::Model> {
    let scoped = session.get_scoped_models();
    if scoped.is_empty() {
        session.get_model_registry().get_available()
    } else {
        scoped.iter().map(|(m, _)| m.clone()).collect()
    }
}

/// `/model <provider>/<id>` 参数补全（对齐 TS `createBaseAutocompleteProvider`
/// 里 modelCommand.getArgumentCompletions：fuzzy 过滤可用模型快照）。
/// `/login` 参数补全：provider `id` / 显示名 fuzzy 过滤（对齐 TS
/// `loginCommand.getArgumentCompletions`）。
fn provider_argument_completions(
    providers: Vec<(String, String)>,
) -> pi_tui::ArgumentCompletionsFn {
    let search: Vec<String> = providers
        .iter()
        .map(|(id, name)| {
            if name.is_empty() {
                id.clone()
            } else {
                format!("{id} {name}")
            }
        })
        .collect();
    let items: Vec<pi_tui::CompletionItem> = providers
        .iter()
        .map(|(id, name)| {
            let label = if name.is_empty() {
                id.clone()
            } else {
                name.clone()
            };
            pi_tui::CompletionItem::new(id.clone(), label, String::new())
        })
        .collect();
    std::sync::Arc::new(move |prefix: String| {
        let search = search.clone();
        let items = items.clone();
        Box::pin(async move {
            let idx = pi_tui::fuzzy::fuzzy_filter_indices(&search, &prefix, |t| t.clone());
            if idx.is_empty() {
                None
            } else {
                Some(idx.into_iter().map(|(i, _)| items[i].clone()).collect())
            }
        })
    })
}

fn model_argument_completions(snapshot: CompletionModelSnapshot) -> pi_tui::ArgumentCompletionsFn {
    std::sync::Arc::new(move |prefix: String| {
        let snapshot = snapshot.clone();
        Box::pin(async move {
            // 每次请求读取实时快照（对齐 TS `getAvailableSnapshot()`）——
            // 否则 `/login` 之后 `/model` 补全仍是启动时的空列表。
            let models = snapshot.read().map(|g| g.clone()).unwrap_or_default();
            // TS getModelSearchText：`id provider provider/id provider id name`。
            let search: Vec<String> = models
                .iter()
                .map(|m| {
                    let name = if m.name.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", m.name)
                    };
                    format!(
                        "{} {} {}/{} {} {}{name}",
                        m.id, m.provider, m.provider, m.id, m.provider, m.id
                    )
                })
                .collect();
            let items: Vec<pi_tui::CompletionItem> = models
                .iter()
                .map(|m| {
                    pi_tui::CompletionItem::new(
                        format!("{}/{}", m.provider, m.id),
                        m.id.clone(),
                        m.provider.clone(),
                    )
                })
                .collect();
            // fuzzy_filter_indices 用 search 文本排序，再映射回 item。
            let idx = pi_tui::fuzzy::fuzzy_filter_indices(&search, &prefix, |t| t.clone());
            if idx.is_empty() {
                None
            } else {
                Some(idx.into_iter().map(|(i, _)| items[i].clone()).collect())
            }
        })
    })
}

/// 包装扩展命令的 `get_argument_completions`（pi-extension-api → pi-tui 类型）。
fn wrap_extension_argument_completions(
    f: pi_extension_api::ArgumentCompletionsFn,
) -> pi_tui::ArgumentCompletionsFn {
    std::sync::Arc::new(move |prefix: String| {
        let f = f.clone();
        Box::pin(async move {
            f(prefix).await.map(|items| {
                items
                    .into_iter()
                    .map(|i| pi_tui::CompletionItem {
                        value: i.value,
                        label: i.label,
                        description: i.description.unwrap_or_default(),
                    })
                    .collect()
            })
        })
    })
}

/// 构建补全命令列表（对齐 TS `createBaseAutocompleteProvider`）：
/// 内建命令（`/model` 带模型参数补全）+ prompt template + 扩展命令
/// + skill 命令（受 `enableSkillCommands` 控制）。
fn build_completion_commands(
    session: &AgentSession,
    model_snapshot: CompletionModelSnapshot,
) -> Vec<pi_tui::CompletionCommand> {
    // pi-rs 已实现的斜杠命令名（见 `slash_command` 的 match）。
    const SUPPORTED: &[&str] = &[
        "new", "name", "model", "compact", "reload", "copy", "login", "logout", "quit",
    ];
    let mut commands: Vec<pi_tui::CompletionCommand> =
        crate::core::slash_commands::builtin_slash_commands()
            .into_iter()
            .filter(|c| SUPPORTED.contains(&c.name.as_str()))
            .map(|c| {
                let cmd = pi_tui::CompletionCommand::new(c.name, c.description);
                match c.argument_hint {
                    Some(hint) => cmd.with_argument_hint(hint),
                    None => cmd,
                }
            })
            .collect();
    // pi-rs 额外命令（TS v0.82.1 无对应内建项）。
    commands.push(pi_tui::CompletionCommand::new("help", "Show commands"));
    commands.push(
        pi_tui::CompletionCommand::new("theme", "Switch theme (dark/light)")
            .with_argument_hint("[dark|light]"),
    );
    // 参数补全：`/model`（实时模型快照）、`/login`（可登录 provider），对齐
    // TS modelCommand/loginCommand.getArgumentCompletions。
    let model_ac = model_argument_completions(model_snapshot);
    let login_ac = provider_argument_completions(login_providers_for(session.get_model_registry()));
    for cmd in &mut commands {
        match cmd.name.as_str() {
            "model" => cmd.argument_completions = Some(model_ac.clone()),
            "login" => cmd.argument_completions = Some(login_ac.clone()),
            _ => {}
        }
    }
    // Prompt template 命令（对齐 TS `templateCommands`）。
    commands.extend(template_completion_commands(&session.prompt_templates()));
    if let Some(registry) = session.get_extension_registry() {
        for rc in registry.commands() {
            let mut cmd = pi_tui::CompletionCommand::new(rc.name.clone(), rc.description.clone());
            if let Some(ac) = rc.get_argument_completions.clone() {
                cmd = cmd.with_argument_completions(wrap_extension_argument_completions(ac));
            }
            commands.push(cmd);
        }
    }
    // Skill 命令（对齐 TS `skillCommandList`，受 `enableSkillCommands` 控制，默认 true）。
    if session.get_enable_skill_commands() {
        if let Some(resources) = session.resource_loader() {
            commands.extend(skill_completion_commands(&resources.skills));
        }
    }
    commands
}

/// Prompt template → 补全命令（对齐 TS `templateCommands`：label = name，
/// `argument-hint` frontmatter 折叠进描述）。
fn template_completion_commands(
    templates: &[crate::core::prompt_templates::PromptTemplate],
) -> Vec<pi_tui::CompletionCommand> {
    templates
        .iter()
        .map(|t| {
            let cmd = pi_tui::CompletionCommand::new(t.name.clone(), t.description.clone());
            match &t.argument_hint {
                Some(hint) => cmd.with_argument_hint(hint.clone()),
                None => cmd,
            }
        })
        .collect()
}

/// Skill → `skill:<name>` 补全命令（对齐 TS `skillCommandList`：label = name）。
fn skill_completion_commands(
    skills: &[crate::core::skills::Skill],
) -> Vec<pi_tui::CompletionCommand> {
    skills
        .iter()
        .map(|s| {
            let name = format!("skill:{}", s.name);
            pi_tui::CompletionCommand::new(name, s.description.clone())
        })
        .collect()
}

/// 解析一次补全请求（slash fuzzy / 命令参数 / `@` 文件走查）。
async fn resolve_completion(
    sources: &CompletionSources,
    req: &pi_tui::CompletionRequest,
) -> Vec<pi_tui::CompletionItem> {
    use pi_tui::components::CompletionTrigger;
    match req.trigger {
        CompletionTrigger::Slash => {
            // TS：命令 fuzzy 过滤（name = 命令名），label = name、描述 = hint — desc。
            let commands = sources
                .commands
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let idx =
                pi_tui::fuzzy::fuzzy_filter_indices(&commands, &req.query, |c| c.name.clone());
            idx.into_iter()
                .map(|(i, _)| {
                    let c = &commands[i];
                    pi_tui::CompletionItem::new(
                        c.name.clone(),
                        c.display_label(),
                        c.display_description(),
                    )
                })
                .collect()
        }
        CompletionTrigger::Argument => {
            let Some(name) = &req.command else {
                return Vec::new();
            };
            // Clone the Arc before awaiting: a `RwLockReadGuard` is not `Send`.
            let completions = {
                let commands = sources
                    .commands
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                commands
                    .iter()
                    .find(|c| c.name == *name)
                    .and_then(|c| c.argument_completions.clone())
            };
            let Some(f) = completions else {
                return Vec::new();
            };
            f(req.query.clone()).await.unwrap_or_default()
        }
        CompletionTrigger::At => {
            // `@` 附件 → fuzzy 走查（ignore ≈ fd）；Tab 强制普通路径 → readdir。
            let cwd = sources.cwd.clone();
            let prefix = req.prefix.clone();
            let (raw, is_at, is_quoted) = pi_tui::completion::parse_path_prefix(&prefix);
            tokio::task::spawn_blocking(move || {
                if is_at {
                    pi_tui::completion::fuzzy_file_suggestions(&cwd, &raw, is_quoted, true, 20)
                } else {
                    // Forced Tab uses the same readdir/prefix walk as v0.87.1
                    // `getFileSuggestions`; it must not switch to `@` semantics.
                    pi_tui::completion::file_suggestions(&cwd, &prefix)
                }
            })
            .await
            .unwrap_or_default()
        }
    }
}

/// Run one effect. This is the only place that performs I/O / touches the
/// agent. `Abort` bypasses the session mutex deliberately (see [`Effect`]).
async fn execute_effect(
    effect: Effect,
    agent_handle: &Arc<Agent>,
    compaction_abort: &crate::core::agent_session::CompactionAbortHandle,
    retry_abort: &crate::core::agent_session::RetryAbortHandle,
    mirrors: &QueueMirrors,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>,
    completion_sources: &Arc<CompletionSources>,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
) {
    match effect {
        Effect::Abort => {
            agent_handle.abort().await;
        }
        Effect::AbortAndClearQueues(current_text) => {
            // TS `restoreQueuedMessagesToEditor({abort:true})` order: clear the agent
            // queue first (so the settled loop can't auto-continue), then abort. The
            // queued text is restored to the editor by `RestoreQueuedToEditor` once
            // the run ends.
            agent_handle.clear_all_queues().await;
            agent_handle.abort().await;
            let _ = cmd_tx.send(AgentCmd::RestoreQueuedToEditor(current_text));
        }
        Effect::ClearAgentQueues => {
            // TS handleDequeue → clearAllQueues 的会话层部分：清空 agent
            // 队列（编辑器还原已在按键处理里用镜像文本完成），镜像由
            // SyncQueueMirrors 清空并发 QueueUpdate（pending 显示归零）。
            agent_handle.clear_all_queues().await;
            let _ = cmd_tx.send(AgentCmd::SyncQueueMirrors);
        }
        Effect::AbortCompaction => {
            // TS compaction_start 把 onEscape 换成 abortCompaction：仅中止
            // 压缩请求本身，不碰当前 run；压缩结束的 CompactionEnd 事件随
            // 后触发状态提示与队列 flush。
            compaction_abort.abort();
        }
        Effect::AbortRetry => {
            // TS auto_retry_start 把 onEscape 换成 abortRetry：中止���避，
            // `_prepare_retry` 的 watch 分支发 AutoRetryEnd(success=false)
            // 清倒计时并提示 Retry cancelled。
            retry_abort.abort();
        }
        Effect::Compact { instructions } => {
            // TS handleCompactCommand → session.compact()：compact() 先
            // abort 在飞 run（TS _disconnectFromAgent + abort），这里同样
            // 先无锁中止再排队压缩任务。错误经 CompactionEnd 事件回显
            //（TS 忽略返回值）。
            agent_handle.abort().await;
            let _ = cmd_tx.send(AgentCmd::Compact { instructions });
        }
        Effect::QueueSteer(text) => {
            enqueue_queued(agent_handle, mirrors, cmd_tx, text, true).await;
        }
        Effect::QueueFollowUp(text) => {
            enqueue_queued(agent_handle, mirrors, cmd_tx, text, false).await;
        }
        Effect::AgentCommand(cmd) => {
            let _ = cmd_tx.send(cmd);
        }
        Effect::RequestCompletion(req) => {
            // 异步补全（对齐 TS requestAutocomplete + debounce + abort）：
            // 过期结果由 Completer 的 request_seq 丢弃。
            let sources = Arc::clone(completion_sources);
            let result_tx = result_tx.clone();
            tokio::spawn(async move {
                if req.debounce_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(req.debounce_ms)).await;
                }
                let items = resolve_completion(&sources, &req).await;
                let _ = result_tx.send(pi_tui::Msg::CompletionResults {
                    seq: req.seq,
                    items,
                });
            });
        }
    }
}

/// TS `_queueSteer`/`_queueFollowUp`：镜像推入 + agent 队列入队。全部绕过
/// session 锁（命令任务整个 run 期间持锁，按键时刻的排队必须即时生效，
/// 否则 is_streaming 判定与 pending 显示都会失效）。按键到 effect 执行之
/// 间 run 可能已结束：此时无人消费队列，触发 settled 续跑。
async fn enqueue_queued(
    agent_handle: &Arc<Agent>,
    mirrors: &QueueMirrors,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>,
    text: String,
    steer: bool,
) {
    let timestamp = chrono::Utc::now().timestamp_millis();
    let message = pi_agent_core::types::AgentMessage::User {
        content: vec![pi_agent_core::pi_ai_types::ContentBlock::text(text.clone())],
        timestamp,
    };
    {
        let mut mirror = if steer {
            mirrors
                .steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        } else {
            mirrors
                .follow_up
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        mirror.push(text);
    }
    if steer {
        agent_handle.steer(message).await;
    } else {
        agent_handle.follow_up(message).await;
    }
    if !agent_handle.state().await.is_streaming {
        let _ = cmd_tx.send(AgentCmd::RunSettledContinuations);
    }
}

// ============================================================================
// Agent command background task (session-locked commands)
// ============================================================================

/// TS `isExtensionCommand`：`/name`（可带参数）命中扩展注册的命令。
fn is_extension_command(sess: &AgentSession, text: &str) -> bool {
    if !text.starts_with('/') {
        return false;
    }
    let command_name = match text.find(' ') {
        Some(idx) => &text[1..idx],
        None => &text[1..],
    };
    sess.get_extension_registry()
        .map(|r| r.commands().iter().any(|c| c.name == command_name))
        .unwrap_or(false)
}

/// 以默认选项执行一次提交（扩展命令立即执行路径；错误回显到 UI）。
async fn run_prompt_default(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    text: &str,
) {
    let result = sess
        .prompt(
            text,
            Some(crate::core::agent_session::PromptOptions {
                expand_prompt_templates: Some(true),
                source: Some("interactive".into()),
                ..Default::default()
            }),
        )
        .await;
    if let Err(e) = result {
        let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), e));
    }
}

/// TS `flushCompactionQueue`：压缩结束后按序投递压缩期间排队的消息。
///
/// - willRetry 且仍在 streaming：全部按模式入 steer/followUp 队列（重试
///   回合消费；扩展命令立即执行）。
/// - 否则：扩展命令先立即执行；第一条非命令消息作为新 prompt（带其模
///   式）；其余按模式入 steer/followUp。
///
/// Rust `prompt()` 会阻塞整个 run，所以空闲时先排队剩余消息（run 的首个
/// turn 边界消费 steering 队列；follow-up 由 run 结束后的 settled 循环消
/// 费）再启动第一条 prompt —— 与 TS "prompt 启动 + 其余排队" 等价。任一
/// 步失败：清会话队列，全部消息还原回 TUI compaction 队列并提示（TS
/// `restoreQueue`）。
async fn flush_compaction_queue(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    messages: Vec<(String, bool)>,
    will_retry: bool,
) {
    if messages.is_empty() {
        return;
    }

    let streaming = sess.is_streaming().await;

    let restore_queue = |error: String| {
        // TS restoreQueue：清会话队列，全部消息还原回 compaction 队列
        // （逆序回填保持原顺序），并提示失败原因。
        for (text, follow_up) in messages.iter().rev() {
            let _ = result_tx.send(pi_tui::Msg::QueueCompactionMessage {
                text: text.clone(),
                follow_up: *follow_up,
            });
        }
        let _ = result_tx.send(pi_tui::Msg::NewMessage(
            "system".into(),
            format!(
                "Failed to send queued message{}: {error}",
                if messages.len() > 1 { "s" } else { "" }
            ),
        ));
    };

    if will_retry && streaming {
        for (text, follow_up) in &messages {
            let outcome = if is_extension_command(sess, text) {
                Some(
                    sess.prompt(
                        text,
                        Some(crate::core::agent_session::PromptOptions {
                            expand_prompt_templates: Some(true),
                            source: Some("interactive".into()),
                            ..Default::default()
                        }),
                    )
                    .await,
                )
            } else if *follow_up {
                let _ = sess.follow_up(text, None).await;
                None
            } else {
                let _ = sess.steer(text, None).await;
                None
            };
            if let Some(Err(e)) = outcome {
                let _ = sess.clear_all_queues().await;
                restore_queue(e);
                return;
            }
        }
        return;
    }

    // 第一条非扩展命令消息作为新 prompt（TS firstPromptIndex）。
    let first_prompt_index = messages
        .iter()
        .position(|(text, _)| !is_extension_command(sess, text));
    let Some(first_prompt_index) = first_prompt_index else {
        // 全部是扩展命令：逐个立即执行（TS：execute them all）。
        for (text, _) in &messages {
            if sess
                .prompt(
                    text,
                    Some(crate::core::agent_session::PromptOptions {
                        expand_prompt_templates: Some(true),
                        source: Some("interactive".into()),
                        ..Default::default()
                    }),
                )
                .await
                .is_err()
            {
                let _ = sess.clear_all_queues().await;
                restore_queue("prompt failed".to_string());
                return;
            }
        }
        return;
    };

    for (text, _) in &messages[..first_prompt_index] {
        if sess
            .prompt(
                text,
                Some(crate::core::agent_session::PromptOptions {
                    expand_prompt_templates: Some(true),
                    source: Some("interactive".into()),
                    ..Default::default()
                }),
            )
            .await
            .is_err()
        {
            let _ = sess.clear_all_queues().await;
            restore_queue("prompt failed".to_string());
            return;
        }
    }

    let (first_text, first_mode) = &messages[first_prompt_index];
    let rest = &messages[first_prompt_index + 1..];
    if !streaming {
        // 空闲：先处理剩余消息，再启动第一条 prompt（见上方说明）。
        // 扩展命令立即执行（TS flushCompactionQueue 对 rest 的 ext 分支）。
        for (text, follow_up) in rest {
            if is_extension_command(sess, text) {
                run_prompt_default(sess, result_tx, text).await;
            } else if *follow_up {
                let _ = sess.follow_up(text, None).await;
            } else {
                let _ = sess.steer(text, None).await;
            }
        }
    }
    let behavior = if *first_mode { "followUp" } else { "steer" };
    let prompt_result = sess
        .prompt(
            first_text,
            Some(crate::core::agent_session::PromptOptions {
                expand_prompt_templates: Some(true),
                source: Some("interactive".into()),
                streaming_behavior: Some(behavior.into()),
                ..Default::default()
            }),
        )
        .await;
    if let Err(e) = prompt_result {
        let _ = sess.clear_all_queues().await;
        restore_queue(e);
        return;
    }
    if streaming {
        // 已在 streaming：prompt(first) 实际按模式入队并立即返回，剩余
        // 消息此刻排队（顺序保持）。
        for (text, follow_up) in rest {
            if is_extension_command(sess, text) {
                run_prompt_default(sess, result_tx, text).await;
            } else if *follow_up {
                let _ = sess.follow_up(text, None).await;
            } else {
                let _ = sess.steer(text, None).await;
            }
        }
    }
}

/// TS `showManagedToolStatus`: warnings get a `Warning: ` prefix, info lines
/// print as-is (both land in the transcript as system messages).
fn managed_tool_status_text(status: &crate::utils::tools_manager::ToolStatus) -> String {
    if status.warning {
        format!("Warning: {}", status.message)
    } else {
        status.message.clone()
    }
}

/// 语义样式：扩展侧的 token → TUI 侧的 token（两套枚举各自独立，避免
/// pi-tui 反向依赖扩展 API）。
fn convert_style(style: pi_extension_api::ToolTextStyle) -> pi_tui::CustomTextStyle {
    use pi_extension_api::ToolTextStyle as From;
    use pi_tui::CustomTextStyle as To;
    match style {
        From::Default => To::Default,
        From::Muted => To::Muted,
        From::Dim => To::Dim,
        From::Accent => To::Accent,
        From::Warning => To::Warning,
        From::Error => To::Error,
        From::Success => To::Success,
        From::Bold => To::Bold,
    }
}

fn convert_span(span: &pi_extension_api::ToolRenderSpan) -> pi_tui::CustomSpan {
    pi_tui::CustomSpan {
        style: convert_style(span.style),
        text: span.text.clone(),
    }
}

fn convert_block(block: &pi_extension_api::ToolRenderBlock) -> pi_tui::CustomBlock {
    use pi_extension_api::ToolRenderBlock as From;
    match block {
        From::Line(spans) => pi_tui::CustomBlock::Line(spans.iter().map(convert_span).collect()),
        From::Spacer => pi_tui::CustomBlock::Spacer,
        From::Markdown(text) => pi_tui::CustomBlock::Markdown(text.clone()),
    }
}

/// 把扩展工具的自定义渲染接进 TUI。
///
/// TUI 只认 [`pi_tui::CustomToolRenderFn`]（纯文本槽位），这里把扩展侧的
/// [`pi_extension_api::ToolRenderFn`] 适配过去：补上 cwd / 展开态 / args /
/// output / details，并把返回的 `ToolRenderOutput` 转成
/// `pi_tui::ToolCustomRender`。
fn install_custom_tool_render(
    model: &mut pi_tui::Model,
    renders: Arc<
        std::sync::RwLock<std::collections::HashMap<String, pi_extension_api::ToolRenderFn>>,
    >,
) {
    if renders.read().map(|r| r.is_empty()).unwrap_or(true) {
        model.set_custom_tool_render(None);
        return;
    }
    model.set_custom_tool_render(Some(Arc::new(
        move |input: &pi_tui::CustomToolRenderInput<'_>| {
            let render = renders.read().ok()?.get(input.name)?.clone();
            let ctx = pi_extension_api::ToolRenderContext {
                tool_name: input.name.to_string(),
                cwd: input.cwd.to_string(),
                expanded: input.expanded,
                args: serde_json::from_str(input.args).unwrap_or(serde_json::Value::Null),
                output: input.output.to_string(),
                details: input.details.cloned(),
                is_error: input.is_error,
            };
            let rendered = render(&ctx)?;
            Some(pi_tui::ToolCustomRender {
                title: rendered.title.iter().map(convert_span).collect(),
                blocks: rendered.blocks.iter().map(convert_block).collect(),
            })
        },
    )));
}

// ============================================================================
// Selector data loading / settings application (agent task side)
// ============================================================================

fn parse_transport_setting(value: &str) -> TransportSetting {
    match value {
        "sse" => TransportSetting::Sse,
        "websocket" => TransportSetting::Websocket,
        "websocket-cached" => TransportSetting::WebsocketCached,
        _ => TransportSetting::Auto,
    }
}

fn transport_setting_name(value: &TransportSetting) -> &'static str {
    match value {
        TransportSetting::Sse => "sse",
        TransportSetting::Websocket => "websocket",
        TransportSetting::WebsocketCached => "websocket-cached",
        TransportSetting::Auto => "auto",
    }
}

fn parse_cache_warming(value: &str) -> CacheWarmingMode {
    match value {
        "off" => CacheWarmingMode::Off,
        "idle" => CacheWarmingMode::Idle,
        _ => CacheWarmingMode::Streaming,
    }
}

fn cache_warming_name(value: CacheWarmingMode) -> &'static str {
    match value {
        CacheWarmingMode::Off => "off",
        CacheWarmingMode::Streaming => "streaming",
        CacheWarmingMode::Idle => "idle",
    }
}

fn parse_project_trust(value: &str) -> DefaultProjectTrust {
    match value {
        "ask" => DefaultProjectTrust::Ask,
        "never" => DefaultProjectTrust::Never,
        _ => DefaultProjectTrust::Always,
    }
}

fn project_trust_name(value: &DefaultProjectTrust) -> &'static str {
    match value {
        DefaultProjectTrust::Ask => "ask",
        DefaultProjectTrust::Always => "always",
        DefaultProjectTrust::Never => "never",
    }
}

async fn set_model_and_report(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    provider: &str,
    model_id: &str,
    persist: bool,
) {
    let model = sess.get_model_registry().find(provider, model_id);
    let Some(model) = model else {
        let _ = result_tx.send(pi_tui::Msg::NewMessage(
            "system".into(),
            format!("Model not found: {provider}/{model_id}"),
        ));
        return;
    };
    let using_subscription = sess.get_model_registry().is_using_subscription(&model);
    let model_reasoning = model.reasoning;
    let model_context_window = model.context_window;
    match sess.set_model(model, persist).await {
        Ok(()) => {
            let _ = result_tx.send(pi_tui::Msg::SetModelName(model_id.to_string()));
            let _ = result_tx.send(pi_tui::Msg::SetProvider(Some(provider.to_string())));
            let _ = result_tx.send(pi_tui::Msg::SetReasoning(model_reasoning));
            let _ = result_tx.send(pi_tui::Msg::SetUsingSubscription(using_subscription));
            let _ = result_tx.send(pi_tui::Msg::SetContextWindow(model_context_window));
            let label = if persist {
                format!("Default model: {provider}/{model_id}")
            } else {
                format!("Switched to {provider}/{model_id}")
            };
            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), label));
        }
        Err(e) => {
            let _ = result_tx.send(pi_tui::Msg::NewMessage(
                "system".into(),
                format!("Failed to switch model: {e}"),
            ));
        }
    }
}

async fn build_model_choices(sess: &AgentSession) -> Vec<ModelChoice> {
    let state = sess.get_state().await;
    let current = format!("{}/{}", state.model.provider, state.model.id);
    let default = sess
        .with_settings(|sm| {
            sm.get_default_provider()
                .zip(sm.get_default_model())
                .map(|(provider, id)| format!("{provider}/{id}"))
        })
        .flatten();
    let mut choices: Vec<ModelChoice> = Vec::new();
    let mut push_choice = |model: &pi_agent_core::pi_ai_types::Model, scoped: bool| {
        let key = format!("{}/{}", model.provider, model.id);
        if let Some(existing) = choices
            .iter_mut()
            .find(|choice| choice.provider == model.provider && choice.id == model.id)
        {
            existing.scoped |= scoped;
            return;
        }
        choices.push(ModelChoice {
            provider: model.provider.clone(),
            id: model.id.clone(),
            scoped,
            current: key == current,
            default: default.as_deref() == Some(key.as_str()),
        });
    };
    for model in sess.get_model_registry().get_available() {
        push_choice(&model, false);
    }
    for (model, _level) in sess.get_scoped_models() {
        push_choice(model, true);
    }
    // Keep the active model visible even if its provider is not in the
    // configured-auth snapshot (e.g. custom stream_fn providers).
    push_choice(&state.model, false);
    choices
}

async fn open_model_selector(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    ui_tx: &tokio::sync::mpsc::UnboundedSender<UiAction>,
    search: Option<String>,
) {
    if let Some(term) = search.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        // TS `findExactModelReferenceMatch` searches the model list even when
        // a provider is configured through a custom stream_fn.
        let exact = sess
            .get_model_registry()
            .get_models()
            .into_iter()
            .find(|choice| {
                let provider_id = format!("{}/{}", choice.provider, choice.id);
                provider_id.eq_ignore_ascii_case(term) || choice.id.eq_ignore_ascii_case(term)
            });
        if let Some(choice) = exact {
            set_model_and_report(sess, result_tx, &choice.provider, &choice.id, false).await;
            return;
        }
    }
    let choices = build_model_choices(sess).await;
    let _ = ui_tx.send(UiAction::OpenSelector(Box::new(SelectorState::model(
        choices, search,
    ))));
}

async fn open_thinking_selector(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    ui_tx: &tokio::sync::mpsc::UnboundedSender<UiAction>,
    search: Option<String>,
) {
    let levels: Vec<String> = sess
        .get_available_thinking_levels()
        .await
        .into_iter()
        .map(str::to_string)
        .collect();
    if let Some(term) = search
        .as_deref()
        .map(str::trim)
        .filter(|term| !term.is_empty())
    {
        let normalized = term.to_lowercase();
        let matched = levels
            .iter()
            .find(|level| level.to_lowercase() == normalized)
            .cloned();
        match matched {
            Some(level) => {
                sess.set_thinking_level(&level, false).await;
                let _ = result_tx.send(pi_tui::Msg::SetThinkingLevel(Some(level.clone())));
                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                    "system".into(),
                    format!("Thinking level: {level}"),
                ));
            }
            None => {
                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                    "system".into(),
                    format!(
                        "Unknown thinking level \"{term}\". Available levels: {}.",
                        if levels.is_empty() {
                            "(none)".to_string()
                        } else {
                            levels.join(", ")
                        }
                    ),
                ));
            }
        }
        return;
    }
    let current = sess.get_thinking_level().await;
    let default_level = sess
        .with_settings(|sm| sm.get_default_thinking_level().map(str::to_string))
        .flatten();
    let selector = SelectorState::thinking(&current, &levels, default_level.as_deref());
    let _ = ui_tx.send(UiAction::OpenSelector(Box::new(selector)));
}

fn settings_selector_items(sess: &AgentSession) -> Vec<SelectorItem> {
    let auto_compact = sess.auto_compaction_enabled();
    let snapshot = sess
        .with_settings(|sm| {
            let steering = match sm.get_steering_mode() {
                SteeringMode::All => "all",
                SteeringMode::OneAtATime => "one-at-a-time",
            };
            let follow_up = match sm.get_follow_up_mode() {
                FollowUpMode::All => "all",
                FollowUpMode::OneAtATime => "one-at-a-time",
            };
            (
                steering,
                follow_up,
                transport_setting_name(&sm.get_transport()),
                cache_warming_name(sm.get_cache_warming_mode()),
                sm.get_hide_thinking_block(),
                sm.get_theme_setting().unwrap_or("dark").to_string(),
                sm.get_default_thinking_level()
                    .unwrap_or(crate::core::defaults::DEFAULT_THINKING_LEVEL)
                    .to_string(),
                sm.get_quiet_startup(),
                project_trust_name(&sm.get_default_project_trust()),
                sm.get_show_cache_miss_notices(),
            )
        })
        .unwrap_or((
            "one-at-a-time",
            "one-at-a-time",
            "auto",
            "streaming",
            false,
            "dark".to_string(),
            crate::core::defaults::DEFAULT_THINKING_LEVEL.to_string(),
            false,
            "always",
            false,
        ));
    let (
        steering,
        follow_up,
        transport,
        cache_warming,
        hide_thinking,
        theme,
        default_thinking,
        quiet_startup,
        project_trust,
        cache_miss_notices,
    ) = snapshot;
    let theme = if theme == "light" { "light" } else { "dark" };
    let fullscreen_copy = sess.get_fullscreen_copy_on_select();
    let autocomplete = sess.get_autocomplete_max_visible().to_string();
    let skill_commands = sess.get_enable_skill_commands();
    let boolean = |value: bool| if value { "true" } else { "false" };
    vec![
        SelectorItem::setting(
            "autocompact",
            "Auto-compact",
            "Automatically compact context when it gets too large",
            &["true", "false"],
            boolean(auto_compact),
        ),
        SelectorItem::setting(
            "steering-mode",
            "Steering mode",
            "Enter while streaming queues steering messages",
            &["one-at-a-time", "all"],
            steering,
        ),
        SelectorItem::setting(
            "follow-up-mode",
            "Follow-up mode",
            "Alt+Enter queues follow-up messages until the agent stops",
            &["one-at-a-time", "all"],
            follow_up,
        ),
        SelectorItem::setting(
            "transport",
            "Transport",
            "Preferred transport for providers that support multiple transports",
            &["sse", "websocket", "websocket-cached", "auto"],
            transport,
        ),
        SelectorItem::setting(
            "cache-warming-mode",
            "Cache warming",
            "Prompt cache warming mode",
            &["off", "streaming", "idle"],
            cache_warming,
        ),
        SelectorItem::setting(
            "theme",
            "Theme",
            "Color theme for the interface",
            &["dark", "light"],
            theme,
        ),
        SelectorItem::setting(
            "hide-thinking",
            "Hide thinking",
            "Hide thinking blocks in assistant responses",
            &["true", "false"],
            boolean(hide_thinking),
        ),
        SelectorItem::setting(
            "default-thinking-level",
            "Default thinking level",
            "Default reasoning effort for new sessions",
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            &default_thinking,
        ),
        SelectorItem::setting(
            "fullscreen-copy-on-select",
            "Fullscreen copy on select",
            "Automatically copy selected text on mouse release; disable to copy with Ctrl+X",
            &["true", "false"],
            boolean(fullscreen_copy),
        ),
        SelectorItem::setting(
            "autocomplete-max-visible",
            "Autocomplete max items",
            "Max visible items in autocomplete dropdown (3-20)",
            &["3", "5", "7", "10", "15", "20"],
            &autocomplete,
        ),
        SelectorItem::setting(
            "skill-commands",
            "Skill commands",
            "Register skills as /skill:name commands",
            &["true", "false"],
            boolean(skill_commands),
        ),
        SelectorItem::setting(
            "quiet-startup",
            "Quiet startup",
            "Disable verbose printing at startup",
            &["true", "false"],
            boolean(quiet_startup),
        ),
        SelectorItem::setting(
            "default-project-trust",
            "Default project trust",
            "Fallback behavior when no extension or saved trust decision decides project trust",
            &["ask", "always", "never"],
            project_trust,
        ),
        SelectorItem::setting(
            "cache-miss-notices",
            "Cache miss notices",
            "Show transcript notices for cache costs and provider recovery diagnostics",
            &["true", "false"],
            boolean(cache_miss_notices),
        ),
    ]
}

async fn open_session_selector(
    sess: &AgentSession,
    ui_tx: &tokio::sync::mpsc::UnboundedSender<UiAction>,
) {
    let cwd = sess.get_cwd().to_string();
    let current_id = sess.get_session_id().to_string();
    let sessions = SessionManager::list(&cwd, None).await;
    let choices = sessions
        .into_iter()
        .map(|info| SessionChoice {
            id: info.id,
            name: info.name,
            path: info.path.to_string_lossy().to_string(),
            modified: info.modified.format("%Y-%m-%d %H:%M").to_string(),
            message_count: info.message_count,
            first_message: info.first_message,
            all_messages_text: info.all_messages_text,
            cwd: info.cwd,
            current: false,
        })
        .map(|mut choice| {
            choice.current = choice.id == current_id;
            choice
        })
        .collect();
    let selector = SelectorState::session(choices);
    let _ = ui_tx.send(UiAction::OpenSelector(Box::new(selector)));
}

async fn apply_setting_update(
    sess: &AgentSession,
    result_tx: &tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    completion_sources: &Arc<CompletionSources>,
    model_snapshot: &CompletionModelSnapshot,
    id: &str,
    value: &str,
) {
    match id {
        "autocompact" => {
            let enabled = value == "true";
            sess.set_auto_compaction_enabled(enabled);
            let _ = result_tx.send(pi_tui::Msg::SetAutoCompact(enabled));
        }
        "steering-mode" => {
            let mode = if value == "all" {
                pi_agent_core::types::QueueMode::All
            } else {
                pi_agent_core::types::QueueMode::OneAtATime
            };
            sess.set_steering_mode(mode).await;
        }
        "follow-up-mode" => {
            let mode = if value == "all" {
                pi_agent_core::types::QueueMode::All
            } else {
                pi_agent_core::types::QueueMode::OneAtATime
            };
            sess.set_follow_up_mode(mode).await;
        }
        "transport" => {
            sess.with_settings(|sm| sm.set_transport(parse_transport_setting(value)));
        }
        "cache-warming-mode" => {
            sess.with_settings(|sm| sm.set_cache_warming_mode(parse_cache_warming(value)));
        }
        "theme" => {
            sess.set_theme_setting(value);
            let theme = if value == "light" {
                pi_tui::Theme::light()
            } else {
                pi_tui::Theme::default()
            };
            let _ = result_tx.send(pi_tui::Msg::SetTheme(theme));
        }
        "hide-thinking" => {
            let hidden = value == "true";
            sess.with_settings(|sm| sm.set_hide_thinking_block(hidden));
            let _ = result_tx.send(pi_tui::Msg::SetHideThinking(hidden));
        }
        "default-thinking-level" => {
            sess.with_settings(|sm| sm.set_default_thinking_level(value));
        }
        "fullscreen-copy-on-select" => {
            let enabled = value == "true";
            sess.set_fullscreen_copy_on_select(enabled);
            let _ = result_tx.send(pi_tui::Msg::SetCopyOnSelect(enabled));
        }
        "autocomplete-max-visible" => {
            if let Ok(max) = value.parse::<u32>() {
                sess.with_settings(|sm| sm.set_autocomplete_max_visible(max));
                let _ = result_tx.send(pi_tui::Msg::SetCompletionMaxVisible(max as usize));
            }
        }
        "skill-commands" => {
            let enabled = value == "true";
            sess.with_settings(|sm| sm.set_enable_skill_commands(enabled));
            let commands = build_completion_commands(sess, model_snapshot.clone());
            if let Ok(mut slot) = completion_sources.commands.write() {
                *slot = commands.clone();
            }
            let _ = result_tx.send(pi_tui::Msg::SetCompletionCommands(commands));
        }
        "quiet-startup" => {
            sess.with_settings(|sm| sm.set_quiet_startup(value == "true"));
        }
        "default-project-trust" => {
            let trust = parse_project_trust(value);
            sess.with_settings(|sm| sm.set_default_project_trust(trust));
        }
        "cache-miss-notices" => {
            sess.with_settings(|sm| sm.set_show_cache_miss_notices(value == "true"));
        }
        _ => {}
    }
}

fn spawn_agent_command_task(
    session: Arc<Mutex<AgentSession>>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<AgentCmd>,
    exit_flag: Arc<std::sync::atomic::AtomicBool>,
    result_tx: tokio::sync::mpsc::UnboundedSender<pi_tui::Msg>,
    model_snapshot: CompletionModelSnapshot,
    completion_sources: Arc<CompletionSources>,
    tool_renders: Arc<
        std::sync::RwLock<std::collections::HashMap<String, pi_extension_api::ToolRenderFn>>,
    >,
    ui_tx: tokio::sync::mpsc::UnboundedSender<UiAction>,
) {
    tokio::spawn(async move {
        while !exit_flag.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => {
                    let sess = session.lock().await;
                    match cmd {
                        AgentCmd::SendMessage(text) => {
                            // Route through session.prompt() like ACP/print/RPC: it runs
                            // extension commands, template/skill expansion, streaming
                            // queueing, compaction, post-run retries, extension continuation,
                            // and maintains `is_agent_run_active`.
                            let result = sess
                                .prompt(
                                    &text,
                                    Some(crate::core::agent_session::PromptOptions {
                                        expand_prompt_templates: Some(true),
                                        source: Some("interactive".into()),
                                        ..Default::default()
                                    }),
                                )
                                .await;
                            if let Err(e) = result {
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    e,
                                ));
                            }
                        }
                        AgentCmd::RunSettledContinuations => {
                            // 排队消息在无活动 run 时入队（按键到 effect 执行
                            // 之间的窗口）：触发 settled 续跑消费队列（对齐
                            // ExtensionCommand 尾部的同款调用）。
                            sess.run_settled_continuations().await;
                        }
                        AgentCmd::Compact { instructions } => {
                            // TS handleCompactCommand：忽略返回值，错误/结果
                            // 经 CompactionEnd 事件回显（TUI 显示 + flush）。
                            let _ = sess.compact(instructions.as_deref()).await;
                        }
                        AgentCmd::FlushCompactionQueue { messages, will_retry } => {
                            flush_compaction_queue(&sess, &result_tx, messages, will_retry).await;
                        }
                        AgentCmd::SyncQueueMirrors => {
                            // TS clearAllQueues 的会话层部分：清空队列镜像 +
                            // agent 队列并发出 QueueUpdate（pending 显示归零）。
                            let _ = sess.clear_all_queues().await;
                        }
                        AgentCmd::AbortBash => sess.abort().await,
                        AgentCmd::SetModel(provider, model_id) => {
                            set_model_and_report(&sess, &result_tx, &provider, &model_id, false)
                                .await;
                        }
                        AgentCmd::SetDefaultModel(provider, model_id) => {
                            set_model_and_report(&sess, &result_tx, &provider, &model_id, true)
                                .await;
                        }
                        AgentCmd::OpenModelSelector(search) => {
                            open_model_selector(&sess, &result_tx, &ui_tx, search).await;
                        }
                        AgentCmd::OpenThinkingSelector(search) => {
                            open_thinking_selector(&sess, &result_tx, &ui_tx, search).await;
                        }
                        AgentCmd::SetDefaultThinkingLevel(level) => {
                            sess.set_thinking_level(&level, true).await;
                            let _ = result_tx
                                .send(pi_tui::Msg::SetThinkingLevel(Some(level.clone())));
                            let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                "system".into(),
                                format!("Default thinking level: {level}"),
                            ));
                        }
                        AgentCmd::OpenSettingsSelector => {
                            let items = settings_selector_items(&sess);
                            let _ = ui_tx.send(UiAction::OpenSelector(Box::new(
                                SelectorState::settings(items),
                            )));
                        }
                        AgentCmd::OpenSessionSelector => {
                            open_session_selector(&sess, &ui_tx).await;
                        }
                        AgentCmd::OpenThemeSelector { current } => {
                            let _ = ui_tx.send(UiAction::OpenSelector(Box::new(
                                SelectorState::theme(&current),
                            )));
                        }
                        AgentCmd::SetThemeSetting(name) => {
                            sess.set_theme_setting(&name);
                        }
                        AgentCmd::SetHideThinkingBlock(hidden) => {
                            sess.with_settings(|sm| sm.set_hide_thinking_block(hidden));
                        }
                        AgentCmd::UpdateSetting { id, value } => {
                            apply_setting_update(
                                &sess,
                                &result_tx,
                                &completion_sources,
                                &model_snapshot,
                                &id,
                                &value,
                            )
                            .await;
                        }
                        AgentCmd::CycleModel(direction) => {
                            // Cycle through available models (real API) and
                            // surface the result in the UI.
                            if let Some((model, _tl, _scoped)) = sess.cycle_model(&direction).await {
                                let _ = result_tx.send(pi_tui::Msg::SetModelName(model.id.clone()));
                                let _ = result_tx.send(pi_tui::Msg::SetProvider(Some(model.provider.clone())));
                                let _ = result_tx.send(pi_tui::Msg::SetReasoning(model.reasoning));
                                let _ = result_tx.send(pi_tui::Msg::SetContextWindow(model.context_window));
                                let using_subscription = sess.get_model_registry().is_using_subscription(&model);
                                let _ = result_tx.send(pi_tui::Msg::SetUsingSubscription(using_subscription));
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    format!("Model: {}", model.id),
                                ));
                            }
                        }
                        AgentCmd::CycleThinkingLevel => {
                            // Cycle through thinking levels (real API).
                            if let Some(level) = sess.cycle_thinking_level().await {
                                let _ = result_tx.send(pi_tui::Msg::SetThinkingLevel(Some(level.clone())));
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    format!("Thinking level: {level}"),
                                ));
                            }
                        }
                        AgentCmd::SetThinkingLevel(level) => {
                            sess.set_thinking_level(&level, false).await;
                            let _ = result_tx.send(pi_tui::Msg::SetThinkingLevel(Some(level.clone())));
                            let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                "system".into(),
                                format!("Thinking level: {level}"),
                            ));
                        }
                        AgentCmd::ExportSession(path) => {
                            match sess.export_html_to_file(path.as_deref()) {
                                Ok(file) => {
                                    let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                        "system".into(),
                                        format!("Exported session to {file}"),
                                    ));
                                }
                                Err(error) => {
                                    let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                        "system".into(),
                                        format!("Export failed: {error}"),
                                    ));
                                }
                            }
                        }
                        AgentCmd::NewSession(parent) => {
                            // TS `newSession()`: session_before_switch can veto;
                            // the outgoing session gets session_shutdown.
                            if sess.session_mgr_new(parent.as_deref()).await {
                                sess.emit_session_start("new").await;
                                // Only clear the transcript once the swap really
                                // happened (TS renders the new session state).
                                let _ = result_tx.send(pi_tui::Msg::ClearScreen);
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    "New session created".into(),
                                ));
                            } else {
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    "New session cancelled by extension".into(),
                                ));
                            }
                        }
                        AgentCmd::SetSessionName(name) => {
                            sess.set_session_name(&name);
                        }
                        AgentCmd::SessionStatus => {
                            let now = chrono::Utc::now().timestamp_millis() as u64;
                            let text = match sess.cache_warming_status().await {
                                Some(status) => format!(
                                    "Prompt cache warming: {}",
                                    crate::core::cache_warmer::format_cache_warming_status(
                                        &status, now
                                    )
                                ),
                                None => "Prompt cache warming: unavailable".to_string(),
                            };
                            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), text));
                        }
                        AgentCmd::ResumeList(query) => {
                            use crate::core::session_manager::SessionManager;
                            let sessions = SessionManager::list(sess.get_cwd(), None).await;
                            let text = match query {
                                None => {
                                    if sessions.is_empty() {
                                        "No saved sessions.".to_string()
                                    } else {
                                        let mut lines = vec!["Saved sessions (newest first):".to_string()];
                                        for info in sessions.iter().take(10) {
                                            let name = info.name.as_deref().unwrap_or("");
                                            lines.push(format!(
                                                "  {}  {}  {}{}",
                                                info.id,
                                                info.modified.format("%Y-%m-%d %H:%M"),
                                                info.path.display(),
                                                if name.is_empty() { String::new() } else { format!("  ({name})") }
                                            ));
                                        }
                                        lines.push("Use `/resume <id>` to load one.".to_string());
                                        lines.join("\n")
                                    }
                                }
                                Some(query) => {
                                    let found = sessions.iter().find(|info| {
                                        info.id == query || info.id.starts_with(&query)
                                    });
                                    match found {
                                        Some(info) => match sess
                                            .session_mgr_switch(&info.path.to_string_lossy(), None)
                                            .await
                                        {
                                            Ok(true) => {
                                                let _ = result_tx.send(pi_tui::Msg::ClearScreen);
                                                format!("Resumed session {}", info.id)
                                            }
                                            Ok(false) => "Resume cancelled by extension".to_string(),
                                            Err(error) => format!("Resume failed: {error}"),
                                        },
                                        None => format!("No session matching `{query}`"),
                                    }
                                }
                            };
                            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), text));
                        }
                        AgentCmd::ImportSession(path) => {
                            let text = match sess.session_mgr_switch(&path, None).await {
                                Ok(true) => {
                                    let _ = result_tx.send(pi_tui::Msg::ClearScreen);
                                    format!("Session imported from: {path}")
                                }
                                Ok(false) => "Import cancelled".to_string(),
                                Err(error) => format!("Failed to import session: {error}"),
                            };
                            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), text));
                        }
                        AgentCmd::DebugInfo => {
                            let session_file = sess
                                .get_session_file()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_else(|| "(not persisted yet)".to_string());
                            let text = format!(
                                "pi-rs {}\ncwd: {}\nsession: {}\nfile: {}",
                                env!("CARGO_PKG_VERSION"),
                                sess.get_cwd(),
                                sess.get_session_id(),
                                session_file
                            );
                            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), text));
                        }
                        AgentCmd::CopySelection(text) => {
                            // App-owned 选区复制（copy-on-select / Ctrl+X
                            // preferSelection）：直接写剪贴板 + 回显结果。
                            if let Err(e) = pi_tui::clipboard::copy_to_clipboard(&text) {
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    format!("Failed to copy to clipboard: {e}"),
                                ));
                            } else {
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    "Copied!".into(),
                                ));
                            }
                        }
                        AgentCmd::CopyLastMessage => {
                            // `/copy`（TS `handleCopyCommand`）：复制最后一条
                            // assistant 消息；没有消息时给错误提示。
                            match sess.get_last_assistant_text().await {
                                Some(text) => {
                                    if let Err(e) = pi_tui::clipboard::copy_to_clipboard(&text) {
                                        let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                            "system".into(),
                                            format!("Failed to copy to clipboard: {e}"),
                                        ));
                                    } else {
                                        let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                            "system".into(),
                                            "Copied last agent message to clipboard".into(),
                                        ));
                                    }
                                }
                                None => {
                                    let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                        "system".into(),
                                        "No agent messages to copy yet.".into(),
                                    ));
                                }
                            }
                        }
                        AgentCmd::LoginApiKey { provider, key } => {
                            // Persist the API key (match TS `loginProvider` →
                            // `AuthStorage.modify`). A newly written credential
                            // is picked up immediately: the registry's resolver
                            // re-reads auth.json on every lookup.
                            let path = crate::config::get_auth_path();
                            let mut storage = AuthStorage::create(path.clone());
                            storage.set(
                                &provider,
                                AuthCredential::ApiKey {
                                    key: Some(key),
                                    env: None,
                                },
                            );
                            let display = get_provider_display_name(&provider)
                                .unwrap_or(provider.as_str())
                                .to_string();
                            let mut message = format!(
                                "Saved API key for {display}. Credentials saved to {}",
                                path.display()
                            );
                            // TS `completeProviderAuthentication`: when no model
                            // is selected, pick the provider's default model so the
                            // user can chat immediately (with guidance when it cannot).
                            let previous = sess.get_model().await;
                            let no_model = previous.id.is_empty() || previous.provider == "unknown";
                            if no_model {
                                let available = sess.get_model_registry().get_available();
                                let provider_models: Vec<_> = available
                                    .into_iter()
                                    .filter(|m| m.provider == provider)
                                    .collect();
                                match DEFAULT_MODEL_PER_PROVIDER.get(provider.as_str()) {
                                    None => message.push_str(&format!(
                                        ". No default model is configured for provider \"{provider}\". Use /model to select a model."
                                    )),
                                    Some(default_id) => {
                                        if provider_models.is_empty() {
                                            message.push_str(
                                                ". No models are available for that provider. Use /model to select a model.",
                                            );
                                        } else if let Some(model) = provider_models
                                            .into_iter()
                                            .find(|m| m.id.as_str() == *default_id)
                                        {
                                            let default_id = model.id.clone();
                                            match sess.set_model(model, false).await {
                                                Ok(()) => message
                                                    .push_str(&format!(". Selected {default_id}.")),
                                                Err(e) => message.push_str(&format!(
                                                    ". Selecting its default model \"{default_id}\" failed: {e}. Use /model to select a model."
                                                )),
                                            }
                                        } else {
                                            message.push_str(&format!(
                                                ". Its default model \"{default_id}\" is not available. Use /model to select a model."
                                            ));
                                        }
                                    }
                                }
                            }
                            // A new credential changes `/model` availability.
                            if let Ok(mut snapshot) = model_snapshot.write() {
                                *snapshot = completion_models(&sess);
                            }
                            let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), message));
                        }
                        AgentCmd::LogoutProvider { provider } => {
                            // `/logout [provider]` — remove credentials stored by
                            // `/login` (match TS `showOAuthSelector("logout")`).
                            let path = crate::config::get_auth_path();
                            let mut storage = AuthStorage::create(path);
                            if provider.is_empty() {
                                let stored = storage.list();
                                let message = if stored.is_empty() {
                                    "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged.".to_string()
                                } else {
                                    format!("Usage: /logout <provider>\nStored credentials: {}", stored.join(", "))
                                };
                                let _ = result_tx.send(pi_tui::Msg::NewMessage("system".into(), message));
                            } else {
                                // Resolve id-or-display-name → provider id.
                                let provider_id = sess
                                    .get_model_registry()
                                    .get_providers()
                                    .into_iter()
                                    .find(|id| {
                                        id.to_lowercase() == provider
                                            || get_provider_display_name(id)
                                                .is_some_and(|n| n.to_lowercase() == provider)
                                    })
                                    .unwrap_or_else(|| provider.clone());
                                storage.remove(&provider_id);
                                let display = get_provider_display_name(&provider_id)
                                    .unwrap_or(provider_id.as_str())
                                    .to_string();
                                // Removing a credential changes `/model` availability.
                                if let Ok(mut snapshot) = model_snapshot.write() {
                                    *snapshot = completion_models(&sess);
                                }
                                let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                    "system".into(),
                                    format!("Removed stored credentials for {display}."),
                                ));
                            }
                        }
                        AgentCmd::ExtensionCommand(cmd_name, args) => {
                            // Run an extension slash command on a blocking thread with
                            // its own runtime: extensions may block (e.g. `ui.confirm`),
                            // and must not occupy a main-runtime worker driving the TUI.
                            let (cmd, ctx_opt) = {
                                if let Some(registry) = sess.get_extension_registry() {
                                    let cmd = registry
                                        .commands()
                                        .iter()
                                        .find(|c| c.name == cmd_name)
                                        .cloned();
                                    (cmd, Some(sess.get_extension_context().clone()))
                                } else {
                                    (None, None)
                                }
                            };
                            drop(sess); // release the lock before blocking
                            if let Some(cmd) = cmd {
                                // 命令执行可能同步入队 follow-up（扩展自动延续
                                // owned prompt）。等命令结束后在 session 上下文
                                // 里消费 settled 队列启动 run（对齐
                                // prompt() 的 _tryExecuteExtensionCommand 尾部）。
                                let handle = tokio::task::spawn_blocking(move || {
                                    let rt = match tokio::runtime::Builder::new_current_thread()
                                        .enable_all()
                                        .build()
                                    {
                                        Ok(rt) => rt,
                                        Err(e) => {
                                            eprintln!("extension runtime: {e}");
                                            return;
                                        }
                                    };
                                    rt.block_on((cmd.execute)(args, ctx_opt.as_ref()));
                                });
                                let _ = handle.await;
                            }
                            // 消费扩展命令入队的 follow-up（对齐 TS 交互模式）。
                            let sess = session.lock().await;
                            sess.run_settled_continuations().await;
                        }
                        AgentCmd::RestoreQueuedToEditor(current_text) => {
                            // TS restoreQueuedMessagesToEditor：clearAllQueues
                            // 拿回排队文本（镜像在 Esc 时未被清，仍保留），与
                            // 当前编辑器文本合并后还原。
                            let (steering, follow_up) = sess.clear_all_queues().await;
                            let mut parts: Vec<String> = steering
                                .into_iter()
                                .chain(follow_up)
                                .filter(|t| !t.trim().is_empty())
                                .collect();
                            if !current_text.trim().is_empty() {
                                parts.push(current_text);
                            }
                            let combined = parts.join("\n\n");
                            if !combined.is_empty() {
                                let _ = result_tx.send(pi_tui::Msg::SetEditorText(combined));
                            }
                        }
                        AgentCmd::ReloadExtensions => {
                            // Reload settings and all discoverable resources, including
                            // project/user skills and prompt templates. Native Rust
                            // extensions remain registered for the session lifetime.
                            sess.reload().await;
                            // 扩展工具可能重新注册：刷新自定义渲染表。
                            if let Ok(mut renders) = tool_renders.write() {
                                *renders = sess.tool_render_fns();
                            }
                            // Refresh the model completion snapshot and the slash-command
                            // completion list so newly discovered `/skill:<name>` calls
                            // appear without restarting the session.
                            if let Ok(mut snapshot) = model_snapshot.write() {
                                *snapshot = completion_models(&sess);
                            }
                            let commands = build_completion_commands(&sess, model_snapshot.clone());
                            if let Ok(mut slot) = completion_sources.commands.write() {
                                *slot = commands.clone();
                            }
                            let _ = result_tx.send(pi_tui::Msg::SetCompletionCommands(commands));
                            let _ = result_tx.send(pi_tui::Msg::NewMessage(
                                "system".into(),
                                "Reloaded settings, skills, prompts, and context files".into(),
                            ));
                        }
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {}
            }
        }
    });
}

/// Bridge agent events → pi-tui messages. The assistant row is opened on
/// `message_start` (TS `AssistantMessageComponent`), not on the first delta, so
/// empty terminal errors still have a row that can display `Error: ...`.
fn spawn_agent_bridge_task(
    mut bridge_rx: tokio::sync::mpsc::UnboundedReceiver<crate::modes::agent_bridge::AgentEvent>,
) -> tokio::sync::mpsc::UnboundedReceiver<pi_tui::Msg> {
    let (agent_tx, agent_rx) = tokio::sync::mpsc::unbounded_channel::<pi_tui::Msg>();
    let atx = agent_tx.clone();
    tokio::spawn(async move {
        use crate::modes::agent_bridge::AgentEvent as BE;
        let mut assistant_stream_open = false;
        while let Some(ev) = bridge_rx.recv().await {
            let msgs: Vec<pi_tui::Msg> = match ev {
                BE::AssistantMessageStart => {
                    if assistant_stream_open {
                        vec![]
                    } else {
                        assistant_stream_open = true;
                        vec![pi_tui::Msg::NewMessage("assistant".into(), String::new())]
                    }
                }
                BE::TextDelta(d) => {
                    let mut v = Vec::new();
                    if !assistant_stream_open {
                        v.push(pi_tui::Msg::NewMessage("assistant".into(), String::new()));
                        assistant_stream_open = true;
                    }
                    v.push(pi_tui::Msg::StreamText(d));
                    v
                }
                BE::ThinkingDelta(d) => {
                    let mut v = Vec::new();
                    if !assistant_stream_open {
                        v.push(pi_tui::Msg::NewMessage("assistant".into(), String::new()));
                        assistant_stream_open = true;
                    }
                    v.push(pi_tui::Msg::StreamThinking(d));
                    v
                }
                BE::MessageEnd {
                    text,
                    thinking,
                    stop_reason,
                    error_message,
                    failed_tool_calls,
                    retry_attempt,
                } => {
                    let mut v = Vec::new();
                    if !assistant_stream_open {
                        // Defensive fallback: every assistant message should be
                        // preceded by `AssistantMessageStart`, but an empty row
                        // is still better than attaching the terminal state to
                        // the previous user message. `MessageEnd` applies the
                        // final text below (provider Done/Error content).
                        v.push(pi_tui::Msg::NewMessage("assistant".into(), String::new()));
                    }
                    // TS synthesizes the abort notice from `session.retryAttempt`
                    // and marks pending tool components failed instead of
                    // showing an assistant-level error line for tool calls.
                    let display_error_message = match stop_reason.as_ref() {
                        Some(pi_agent_core::pi_ai_types::StopReason::Aborted) => {
                            Some(if retry_attempt > 0 {
                                format!(
                                    "Aborted after {retry_attempt} retry attempt{}",
                                    if retry_attempt > 1 { "s" } else { "" }
                                )
                            } else {
                                "Operation aborted".to_string()
                            })
                        }
                        _ => error_message.clone().filter(|message| !message.is_empty()),
                    };
                    let has_failed_tools = !failed_tool_calls.is_empty();
                    if has_failed_tools {
                        let output = display_error_message
                            .clone()
                            .unwrap_or_else(|| "Error".to_string());
                        for (call_id, name, args) in failed_tool_calls {
                            v.push(pi_tui::Msg::ToolStart(call_id.clone(), name.clone(), args));
                            v.push(pi_tui::Msg::ToolEnd(call_id.clone(), name.clone(), true));
                            v.push(pi_tui::Msg::SetToolOutput(call_id, name, output.clone()));
                        }
                    }
                    let stop = if has_failed_tools {
                        None
                    } else {
                        stop_reason.and_then(|r| match r {
                            pi_agent_core::pi_ai_types::StopReason::Length => {
                                Some(pi_tui::app::StopReason::Length)
                            }
                            pi_agent_core::pi_ai_types::StopReason::Aborted => {
                                Some(pi_tui::app::StopReason::Aborted)
                            }
                            pi_agent_core::pi_ai_types::StopReason::Error => {
                                Some(pi_tui::app::StopReason::Error)
                            }
                            _ => None,
                        })
                    };
                    v.push(pi_tui::Msg::MessageEnd {
                        text,
                        thinking,
                        stop_reason: stop,
                        error_message: display_error_message,
                    });
                    assistant_stream_open = false;
                    v
                }
                BE::UserMessage(text) => vec![pi_tui::Msg::NewMessage("user".into(), text)],
                // Run-active lifecycle comes from session events (AgentStart →
                // AgentSettled = TS `isStreaming = _isAgentRunActive`), not the
                // per-prompt core AgentStart/AgentEnd (which would blink the spinner).
                BE::AgentRunStart | BE::AgentRunEnd => vec![],
                BE::ToolStart(call_id, name, args) => {
                    vec![pi_tui::Msg::ToolStart(call_id, name, args)]
                }
                BE::ToolEnd(call_id, name, e) => vec![pi_tui::Msg::ToolEnd(call_id, name, e)],
                BE::ToolOutput(call_id, name, o) => {
                    vec![pi_tui::Msg::SetToolOutput(call_id, name, o)]
                }
                BE::ToolTruncation(call_id, t) => vec![pi_tui::Msg::SetToolTruncation(call_id, t)],
                BE::ToolDetails(call_id, d) => vec![pi_tui::Msg::SetToolDetails(call_id, d)],
            };
            for m in msgs {
                if atx.send(m).is_err() {
                    break;
                }
            }
        }
    });
    agent_rx
}

// ============================================================================
// run (grok `app/event_loop.rs`)
// ============================================================================

/// Run the interactive TUI mode.
/// Mirrors the original InteractiveMode.run().
pub async fn run_interactive_mode(mut session: AgentSession) -> i32 {
    // Theme auto-detection (TS `InteractiveThemeController`): COLORFGBG → OSC 11
    // → env → dark fallback. OSC 11 needs raw mode and must run before the
    // crossterm EventStream starts (it would swallow the OSC reply).
    let theme_detection = {
        let _ = crossterm::terminal::enable_raw_mode();
        let detection =
            pi_tui::detect::detect_terminal_background_theme(std::time::Duration::from_millis(100));
        let _ = crossterm::terminal::disable_raw_mode();
        detection
    };
    let theme_setting = session.get_theme_setting();
    let resolved_theme = resolve_theme_setting(theme_setting.as_deref(), theme_detection.theme);
    // TS `applyFromSettings`：无显式设置且探测为 high confidence 时把
    // 探测结果写入 settings（避免每次启动重复探测）。
    if theme_setting.is_none() && theme_detection.confidence_high() {
        session.set_theme_setting(theme_detection.theme.name());
    }

    let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen,);

    let mut terminal = match pi_tui::Terminal::new() {
        Ok(t) => t,
        Err(e) => {
            restore_terminal();
            eprintln!("Failed to initialize terminal: {e}");
            return 1;
        }
    };

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));

    // ── Extension command snapshot + initial model name ──────────────────
    // (plain &self accessors — the session mutex is only needed inside the
    // background task; the model was already resolved at session creation)
    let (ext_commands, skill_commands, initial_model_name, cwd) = {
        let cmds = session
            .get_extension_registry()
            .map(|r| r.commands().iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        let skills = if session.get_enable_skill_commands() {
            session
                .resource_loader()
                .map(|r| {
                    r.skills
                        .iter()
                        .map(|s| format!("skill:{}", s.name))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let model_id = session.get_state().await.model.id.clone();
        let cwd = session.get_cwd().to_string();
        (cmds, skills, model_id, cwd)
    };

    // ── Extension UI bridge: wire dialogs/notifications to the TUI ───────
    // (must happen before the session is shared with the background task)
    let (ui_ctx, ui_tx, mut ui_rx, editor_text_handle) = create_tui_ui_context();
    session.set_extension_ui_context(ui_ctx);
    // 扩展错误 → 系统消息（对齐 TS interactive-mode `showExtensionError`：
    // 错误以文本形式进入聊天区，而不是写 stderr 污染备用屏幕）。
    let extension_error_tx = ui_tx.clone();
    session.set_extension_error_listener(Some(Box::new(move |err| {
        let _ = extension_error_tx.send(UiAction::Notify(format!(
            "Extension \"{}\" error: {}",
            err.extension_path, err.error
        )));
    })));
    // TUI 模式标记：扩展据此展示 TUI 交互菜单（对齐 TS
    // `ctx.mode === "tui"`）。
    session.set_extension_mode("tui");

    let mut state = AppState::new(cols, rows, ext_commands, skill_commands);
    state.ui_tx = Some(ui_tx.clone());
    #[cfg(feature = "mcp")]
    {
        state.mcp_connections = session.mcp_connections();
    }

    // `/login` provider snapshot (match TS `getLoginProviderOptions`, which
    // iterates all *registered* providers regardless of whether their model
    // catalog is currently populated) — so built-ins with no bundled models
    // (e.g. `opencode-go`) are login-able too.
    state.login_providers = login_providers_for(session.get_model_registry());

    // ── 补全（对齐 TS createBaseAutocompleteProvider + autocompleteMaxVisible）──
    let model_snapshot: CompletionModelSnapshot =
        Arc::new(std::sync::RwLock::new(completion_models(&session)));
    let completion_commands = build_completion_commands(&session, model_snapshot.clone());
    state
        .model
        .completer
        .set_commands(completion_commands.clone());
    state
        .model
        .completer
        .set_max_visible(session.get_autocomplete_max_visible() as usize);
    let completion_sources = Arc::new(CompletionSources {
        commands: std::sync::RwLock::new(completion_commands),
        cwd: cwd.clone(),
    });

    // 探测/设置解析出的初始主题（TS `initTheme(activeThemeName)`）；
    // 只有 "light" 内置主题名会切到浅色，其余（含自定义主题名，pi-rs
    // 无自定义主题系统）落到 dark。
    if resolved_theme.as_deref() == Some("light") {
        state.model.theme = pi_tui::Theme::light();
    }
    state.model.model_name = initial_model_name;
    state.model.hide_thinking = session
        .with_settings(|sm| sm.get_hide_thinking_block())
        .unwrap_or(false);
    state.model.auto_compact = session.auto_compaction_enabled();
    // TS `fullscreenCopyOnSelect`（默认 true）：松手即复制选区。
    state
        .model
        .set_copy_on_select(session.get_fullscreen_copy_on_select());
    // ── 扩展工具自定义渲染（TS `renderCall` / `renderResult`）──
    // 共享表：启动时装一次，`/reload` 后原地刷新（扩展工具重新注册）。
    let tool_renders: Arc<
        std::sync::RwLock<std::collections::HashMap<String, pi_extension_api::ToolRenderFn>>,
    > = Arc::new(std::sync::RwLock::new(session.tool_render_fns()));
    install_custom_tool_render(&mut state.model, Arc::clone(&tool_renders));
    state.model.cwd = cwd.clone();
    state.model.git_branch = current_git_branch(&cwd);
    // ── TS footer data: session name + model identity (provider, reasoning,
    //    context window, thinking level) — plain &self accessors. ────────
    state.model.session_name = session.get_session_name();
    {
        let model = session.get_state().await.model;
        // Distinct providers with available models (TS
        // `updateAvailableProviderCount`): the footer only shows the
        // `(provider)` prefix when more than one is configured.
        let mut providers: Vec<String> = completion_models(&session)
            .into_iter()
            .map(|m| m.provider)
            .collect();
        providers.sort();
        providers.dedup();
        state.model.available_provider_count = providers.len();
        // Subscription-backed provider (TS `usingSubscription`: Kimi Coding
        // or OAuth) → footer appends ` (sub)` to the cost.
        state.model.using_subscription = session.get_model_registry().is_using_subscription(&model);
        state.model.experimental = crate::core::experimental::are_experimental_features_enabled();
        state.model.provider = Some(model.provider);
        state.model.reasoning = model.reasoning;
        state.model.context_window = model.context_window;
        state.model.thinking_level = Some(session.get_thinking_level().await);
    }

    // ── TS `rebuildChatFromMessages`：恢复会话时把历史渲染进转录区 ──
    // （否则 agent 上下文恢复了、TUI 却是空的；只对有持久化上下文的会话做）。
    let restored_items = transcript_items_from_session(&session);
    if !restored_items.is_empty() {
        state.model.hydrate_transcript(&restored_items);
    }

    let (mut input_rx, shutdown_guard) = match terminal.start() {
        Ok(r) => r,
        Err(e) => {
            restore_terminal();
            eprintln!("Failed to start terminal input: {e}");
            return 1;
        }
    };

    // ── Agent command channel + background task ───────────────────────────
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<AgentCmd>();
    // Result channel: the background task reports command outcomes (model
    // changes, thinking level) back into the TUI event stream.
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel::<pi_tui::Msg>();
    // Shared session-manager handle for the exit resume hint. Captured before
    // the session is wrapped in the outer mutex so the hint can be built on
    // quit without waiting for a possibly in-flight agent run to release it.
    let exit_session_manager = session.session_manager_handle();
    let session = Arc::new(Mutex::new(session));
    // ── 会话事件订阅（对齐 TS session.subscribe）：queue_update → pending
    // 显示；compaction_start/end → 压缩状态 + 队列 flush 触发。 ──
    // 无锁压缩中止句柄：压缩运行在持有 session 锁的任务里，命令通道中止
    // 会排在锁后面；句柄只碰 std Mutex，Esc 可即时中止（TS abortCompaction）。
    let compaction_abort = session.lock().await.compaction_abort_handle();
    let retry_abort = session.lock().await.retry_abort_handle();
    let queue_mirrors = {
        let (steering, follow_up) = session.lock().await.queue_mirror_handles();
        QueueMirrors {
            steering,
            follow_up,
        }
    };
    {
        let ev_tx = result_tx.clone();
        session
            .lock()
            .await
            .subscribe_session_events(std::sync::Arc::new(move |event| {
                let msg = match event {
                    // Session-level run-active flag (TS `isStreaming = _isAgentRunActive`):
                    // set on agent_start, cleared on agent_settled (after retries/
                    // compaction/queued continuations), so "working" stays accurate
                    // across continuations.
                    AgentSessionEvent::AgentStart => Some(pi_tui::Msg::AgentStart),
                    AgentSessionEvent::AgentSettled => Some(pi_tui::Msg::AgentEnd),
                    AgentSessionEvent::QueueUpdate {
                        steering,
                        follow_up,
                    } => Some(pi_tui::Msg::SetPendingQueues {
                        steering,
                        follow_up,
                    }),
                    AgentSessionEvent::CompactionStart { reason } => {
                        Some(pi_tui::Msg::CompactionStart {
                            manual: matches!(reason, CompactionReason::Manual),
                            overflow: matches!(reason, CompactionReason::Overflow),
                        })
                    }
                    AgentSessionEvent::CompactionEnd {
                        reason,
                        will_retry,
                        aborted,
                        error_message,
                        ..
                    } => Some(pi_tui::Msg::CompactionEnd {
                        will_retry,
                        aborted,
                        manual: matches!(reason, CompactionReason::Manual),
                        error_message,
                    }),
                    AgentSessionEvent::AutoRetryStart {
                        attempt,
                        max_attempts,
                        delay_ms,
                        ..
                    } => Some(pi_tui::Msg::RetryCountdown {
                        attempt,
                        max_attempts,
                        delay_ms,
                        error_message: None,
                        esc_aborts: true,
                    }),
                    AgentSessionEvent::AutoRetryEnd {
                        success,
                        attempt,
                        final_error,
                        ..
                    } => Some(pi_tui::Msg::RetryEnd {
                        success,
                        attempt,
                        final_error,
                    }),
                    AgentSessionEvent::SummarizationRetryScheduled {
                        attempt,
                        max_attempts,
                        delay_ms,
                        error_message,
                        ..
                    } => Some(pi_tui::Msg::RetryCountdown {
                        attempt,
                        max_attempts,
                        delay_ms,
                        error_message: Some(error_message),
                        // TS summarization_retry_scheduled 不替换 onEscape：
                        // Esc 仍走 abortCompaction。
                        esc_aborts: false,
                    }),
                    AgentSessionEvent::SummarizationRetryAttemptStart { .. }
                    | AgentSessionEvent::SummarizationRetryFinished {} => {
                        Some(pi_tui::Msg::RetryAttemptStart)
                    }
                    _ => None,
                };
                if let Some(m) = msg {
                    let _ = ev_tx.send(m);
                }
            }));
    }
    let bg_session = session.clone();
    let bg_exit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bg_exit_flag = bg_exit.clone();
    spawn_agent_command_task(
        bg_session,
        cmd_rx,
        bg_exit_flag,
        result_tx.clone(),
        model_snapshot.clone(),
        completion_sources.clone(),
        Arc::clone(&tool_renders),
        ui_tx.clone(),
    );

    // ── Managed tool prewarm (TS `ensureTool("fd")`/`ensureTool("rg")`,
    //    interactive-mode.ts:1076) ─────────────────────────────────────────
    // Resolve (and, if missing, download) the search binaries in the
    // background so the first grep/find call never stalls on a download.
    // Statuses land in the transcript like TS `showManagedToolStatus`; a
    // machine that already has both binaries prints nothing. TS awaits the
    // pair before wiring the submit handler — Rust keeps startup instant
    // (DEVIATIONS #31).
    for tool in ["fd", "rg"] {
        let status_tx = result_tx.clone();
        tokio::spawn(async move {
            let on_status = move |status: crate::utils::tools_manager::ToolStatus| {
                let text = managed_tool_status_text(&status);
                let _ = status_tx.send(pi_tui::Msg::NewMessage("system".to_string(), text));
            };
            let _ =
                crate::utils::tools_manager::ensure_tool_with_status_async(tool, on_status).await;
        });
    }

    // ── Subscribe agent events (lock-and-release) ───────────────────────
    // Keep an `Arc<Agent>` handle for abort: `abort()` is `&self` and must
    // NOT be routed through the session mutex — `prompt()` holds the
    // lock for the whole run, so a queued Abort command would only execute
    // after the run finishes (never, for a long run).
    let (bridge_tx, bridge_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::modes::agent_bridge::AgentEvent>();
    let agent_handle = {
        let mut sess = session.lock().await;
        crate::modes::agent_bridge::subscribe_agent(&mut sess, bridge_tx).await;
        sess.agent_handle()
    }; // Lock released — background task can now use the session

    // Keep a session handle for the event loop to refresh status-bar data
    // (context usage) between runs — never during a run (mutex is held).
    let ui_session = session.clone();

    let mut agent_rx = spawn_agent_bridge_task(bridge_rx);

    // ── Event loop: Action → update → effects → execute ──────────────────
    // Event-driven rendering (Elm style): draw only when state changed.
    // 首次渲染（行级差分渲染器，见下方主循环）。
    {
        let _ = terminal.ratatui_terminal().autoresize();
        let mut frame = terminal.ratatui_terminal().get_frame();
        let area = frame.area();
        app::view(&mut state.model, &mut frame);
        let cursor = state.model.cursor_pos.take();
        let lines = pi_tui::line_screen::buffer_to_lines(frame.buffer_mut());
        let _ = state
            .line_screen
            .render(&lines, cursor, area.width, area.height);
        terminal.ratatui_terminal().swap_buffers();
    }

    let mut tick_timer = tokio::time::interval(tokio::time::Duration::from_millis(SPINNER_TICK_MS));
    let mut last_draw = Instant::now();
    let mut pending_redraw = false;
    loop {
        if state.quit {
            break;
        }

        let frame_deadline = tokio::time::Instant::from_std(last_draw)
            + tokio::time::Duration::from_millis(STREAM_FRAME_INTERVAL_MS);
        let action = tokio::select! {
            // Flush a stream-deferred redraw once the frame interval elapsed.
            _ = tokio::time::sleep_until(frame_deadline), if pending_redraw => None,
            _ = tick_timer.tick() => Some(Action::Tick),
            Some(input) = input_rx.recv() => {
                match input {
                    pi_tui::terminal::InputEvent::Key(key) => {
                        use crossterm::event::KeyEventKind;
                        if key.kind != KeyEventKind::Press {
                            continue;
                        }
                        Some(Action::Key(key))
                    }
                    pi_tui::terminal::InputEvent::ScrollUp(lines) => {
                        Some(Action::Agent(pi_tui::Msg::ScrollUp(lines)))
                    }
                    pi_tui::terminal::InputEvent::ScrollDown(lines) => {
                        Some(Action::Agent(pi_tui::Msg::ScrollDown(lines)))
                    }
                    // Non-wheel mouse events drive app-owned text selection
                    // (TS `TuiAltScreen.handleMouseEvent`). Pure motion events
                    // (`?1003h` all-motion tracking) carry no selection
                    // meaning and must not force a redraw on every move.
                    pi_tui::terminal::InputEvent::Mouse(mouse) => {
                        if matches!(mouse.kind, crossterm::event::MouseEventKind::Moved) {
                            continue;
                        }
                        Some(Action::Agent(pi_tui::Msg::Mouse(mouse)))
                    }
                    // Focus loss cancels an in-progress selection grip
                    // (TS `FOCUS_OUT`).
                    pi_tui::terminal::InputEvent::FocusLost => {
                        Some(Action::Agent(pi_tui::Msg::FocusLost))
                    }
                    // Bracketed paste → editor `handle_paste` (TS `handlePaste`).
                    pi_tui::terminal::InputEvent::Paste(text) => {
                        Some(Action::Agent(pi_tui::Msg::Paste(text)))
                    }
                    // 尺寸变化：更新模型 + 强制全量重绘（见下方 resize 分支）。
                    pi_tui::terminal::InputEvent::Resize(w, h) => {
                        Some(Action::Agent(pi_tui::Msg::Resize(w, h)))
                    }
                }
            }
            Some(msg) = agent_rx.recv() => Some(Action::Agent(msg)),
            Some(msg) = result_rx.recv() => Some(Action::Agent(msg)),
            Some(action) = ui_rx.recv() => Some(Action::Ui(action)),
        };

        let mut redraw = pending_redraw;
        let mut stream_redraw = false;
        if let Some(action) = action {
            // Streaming content/tool updates can arrive far faster than a
            // terminal frame; coalesce those redraws into at most one frame
            // per interval so input (scrolling up while a response streams)
            // stays responsive.
            stream_redraw = matches!(
                &action,
                Action::Agent(
                    pi_tui::Msg::StreamText(_)
                        | pi_tui::Msg::StreamThinking(_)
                        | pi_tui::Msg::SetToolOutput(..)
                        | pi_tui::Msg::SetToolDetails(..)
                        | pi_tui::Msg::SetToolTruncation(..)
                )
            );
            let is_tick = matches!(&action, Action::Tick);
            let outcome = update(&mut state, action);
            // Keep `ui.getEditorText` in sync with the live editor (the extension
            // API is synchronous, so it reads this handle instead of the state).
            if let Ok(mut text) = editor_text_handle.lock() {
                *text = state.model.input.value().to_string();
            }
            redraw |= outcome.redraw;
            if is_tick {
                redraw |= refresh_status(&mut state, &ui_session).await;
            }
            for effect in outcome.effects {
                execute_effect(
                    effect,
                    &agent_handle,
                    &compaction_abort,
                    &retry_abort,
                    &queue_mirrors,
                    &cmd_tx,
                    &completion_sources,
                    &result_tx,
                )
                .await;
            }
            if state.quit {
                break;
            }
        }
        if redraw
            && stream_redraw
            && last_draw.elapsed() < tokio::time::Duration::from_millis(STREAM_FRAME_INTERVAL_MS)
        {
            pending_redraw = true;
            continue;
        }
        if redraw {
            // Line-level diff rendering (TS `TuiAltScreen.doRender`): compare and
            // rewrite whole lines; full clear only on first frame/resize. `get_frame()`
            // doesn't autoresize, so sync the buffer manually on size change.
            let _ = terminal.ratatui_terminal().autoresize();
            let mut frame = terminal.ratatui_terminal().get_frame();
            let area = frame.area();
            app::view(&mut state.model, &mut frame);
            let cursor = state.model.cursor_pos.take();
            let lines = pi_tui::line_screen::buffer_to_lines(frame.buffer_mut());
            let _ = state
                .line_screen
                .render(&lines, cursor, area.width, area.height);
            terminal.ratatui_terminal().swap_buffers();
            last_draw = Instant::now();
        }
        pending_redraw = false;
    }

    // ── Cleanup ──────────────────────────────────────────────────────────
    bg_exit.store(true, std::sync::atomic::Ordering::SeqCst);
    shutdown_guard.shutdown();
    // Kill any background processes left running by bash commands (matching
    // TS interactive-mode shutdown which calls `killTrackedDetachedChildren()`).
    crate::utils::shell::kill_tracked_detached_children();
    // 对齐 TS `InteractiveMode.shutdown`：TUI 停掉之后、进程退出之前向扩展
    // 发 `session_shutdown(reason="quit")`（扩展据此清理 socket/子进程等）。
    // 后台 run 仍持锁时最多等 2s，之后放弃（不能因为清理卡住退出）。
    if let Ok(guard) = tokio::time::timeout(std::time::Duration::from_secs(2), session.lock()).await
    {
        guard.dispatch_shutdown("quit", None).await;
    }
    restore_terminal();
    // TS `InteractiveMode.shutdown`: after the TUI has left the alternate
    // screen, print the resume hint to the parent terminal so it survives
    // process exit. `formatResumeCommand` returns `None` for TTY-less stdout,
    // in-memory sessions, or a not-yet-written session file.
    if let Some(resume_command) = format_resume_command(
        &exit_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    ) {
        println!("{} {resume_command}", "To resume this session:".dim());
    }
    0
}

/// Best-effort current git branch of `cwd` (`git rev-parse --abbrev-ref
/// HEAD`). `None` when the directory isn't a git worktree or git is absent.
fn current_git_branch(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Cumulative token/cost totals from all session entries (TS
/// `createUsageTotals` + `addUsageToTotals`): assistant messages, tool
/// results, compaction and branch summaries.
fn usage_totals_from_entries(
    entries: &[&crate::core::session_manager::SessionEntry],
) -> pi_tui::app::UsageTotals {
    let mut totals = pi_tui::app::UsageTotals::default();
    for entry in entries {
        let entry: &crate::core::session_manager::SessionEntry = entry;
        let usage: Option<&serde_json::Value> = match entry {
            crate::core::session_manager::SessionEntry::Message { message, .. } => {
                match message.get("role").and_then(|r| r.as_str()) {
                    Some("assistant") | Some("toolResult") => message.get("usage"),
                    _ => None,
                }
            }
            crate::core::session_manager::SessionEntry::Compaction { usage, .. }
            | crate::core::session_manager::SessionEntry::BranchSummary { usage, .. } => {
                usage.as_ref()
            }
            _ => None,
        };
        if let Some(u) = usage {
            totals.input += u.get("input").and_then(|v| v.as_u64()).unwrap_or(0);
            totals.output += u.get("output").and_then(|v| v.as_u64()).unwrap_or(0);
            totals.cache_read += u.get("cacheRead").and_then(|v| v.as_u64()).unwrap_or(0);
            totals.cache_write += u.get("cacheWrite").and_then(|v| v.as_u64()).unwrap_or(0);
            totals.cost += u
                .get("cost")
                .and_then(|c| c.get("total"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            // Latest assistant message's cache hit rate (TS
            // `latestCacheHitRate`).
            if matches!(
                entry,
                crate::core::session_manager::SessionEntry::Message { message, .. }
                    if message.get("role").and_then(|r| r.as_str()) == Some("assistant")
            ) {
                let input = u.get("input").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_read = u.get("cacheRead").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_write = u.get("cacheWrite").and_then(|v| v.as_u64()).unwrap_or(0);
                let prompt_tokens = input + cache_read + cache_write;
                totals.cache_hit_rate = if prompt_tokens > 0 {
                    Some(cache_read as f64 / prompt_tokens as f64 * 100.0)
                } else {
                    None
                };
            }
        }
    }
    totals
}

/// Refresh status-bar data derived from the session (context usage, throttled
/// to ~1/s) and the in-memory streaming elapsed timer. Returns true if the
/// view changed and needs a redraw.
async fn refresh_status(state: &mut AppState, session: &Arc<Mutex<AgentSession>>) -> bool {
    let mut changed = false;

    // Context usage + footer stats: only query between runs (the agent
    // holds the session mutex during a run) and throttled to once per
    // second.
    if state.last_status_refresh.elapsed().as_secs() >= 1 {
        state.last_status_refresh = Instant::now();
        if let Ok(sess) = session.try_lock() {
            if let Some(usage) = sess.get_context_usage().await {
                let pct = usage.usage_percentage();
                if (pct - state.model.context_usage_pct).abs() > f64::EPSILON {
                    state.model.context_usage_pct = pct;
                    changed = true;
                }
                if usage.context_window != state.model.context_window {
                    state.model.context_window = usage.context_window;
                    changed = true;
                }
                if !state.model.context_usage_known {
                    state.model.context_usage_known = true;
                    changed = true;
                }
            } else if state.model.context_usage_known {
                // TS `getContextUsage()` returns `percent: null` after a
                // compaction with no post-compaction assistant usage, so the
                // footer falls back to `?` until the next LLM response.
                state.model.context_usage_known = false;
                changed = true;
            }
            // Cumulative token/cost totals (TS FooterComponent reads the
            // session entries on every render).
            let totals = usage_totals_from_entries(&sess.get_session_manager().get_entries());
            if totals != state.model.usage_totals {
                state.model.usage_totals = totals;
                changed = true;
            }
        }
    }

    // Streaming elapsed timer.
    if state.model.is_streaming {
        let start = *state.stream_started_at.get_or_insert_with(Instant::now);
        let secs = start.elapsed().as_secs();
        if secs != state.model.elapsed_secs {
            state.model.elapsed_secs = secs;
            changed = true;
        }
    } else if state.stream_started_at.take().is_some() {
        state.model.elapsed_secs = 0;
        changed = true;
    }

    changed
}

/// Build the restored-transcript items for the current session (TS
/// `rebuildChatFromMessages` → `renderSessionEntries` → `renderSessionItems`).
///
/// Walks the compaction-aware context entries and converts each to UI items:
/// user/assistant messages, tool rows (results matched back by `tool_call_id`),
/// and compaction/branch summaries as system notices.
fn transcript_items_from_session(session: &AgentSession) -> Vec<app::TranscriptItem> {
    let entries = session.get_session_manager().build_context_entries();
    transcript_items_from_entries(&entries)
}

/// Convert compaction-aware context entries into transcript items.
fn transcript_items_from_entries(
    entries: &[crate::core::session_manager::SessionEntry],
) -> Vec<app::TranscriptItem> {
    let mut items = Vec::new();
    for entry in entries {
        for message in crate::core::compaction::session_entry_to_context_messages(entry) {
            append_message_items(&mut items, &message);
        }
    }
    items
}

/// Convert one context message into transcript items, mirroring the TS
/// `renderSessionItems` assistant/toolResult handling.
fn append_message_items(items: &mut Vec<app::TranscriptItem>, message: &AgentMessage) {
    use pi_agent_core::pi_ai_types::{ContentBlock, StopReason};

    fn texts(content: &[ContentBlock]) -> String {
        content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
    fn thinking_text(content: &[ContentBlock]) -> String {
        content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Thinking { thinking, .. } => Some(thinking.clone()),
                _ => None,
            })
            .collect()
    }

    match message {
        // System messages are prompt/tool deltas, not transcript rows.
        AgentMessage::System { .. } => {}
        AgentMessage::User { content, .. } => {
            let text = texts(content);
            if !text.is_empty() {
                items.push(message_item("user", text));
            }
        }
        AgentMessage::Assistant {
            content,
            stop_reason,
            error_message,
            ..
        } => {
            let text = texts(content);
            let thinking = thinking_text(content);
            // TS: aborted/error assistant messages mark their tool components
            // as failed with the stop message, instead of waiting for results.
            let failed = matches!(
                stop_reason,
                Some(StopReason::Aborted) | Some(StopReason::Error)
            );
            let has_tool_calls = content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
            let terminal_notice = matches!(
                stop_reason,
                Some(StopReason::Error | StopReason::Aborted | StopReason::Length)
            ) || error_message
                .as_deref()
                .is_some_and(|message| !message.is_empty());
            let show_terminal_notice = terminal_notice && !(failed && has_tool_calls);
            if !text.is_empty() || !thinking.is_empty() || show_terminal_notice {
                items.push(app::TranscriptItem::Message {
                    role: "assistant".to_string(),
                    text,
                    thinking,
                    // With tool calls TS puts the failure on the pending tool
                    // components and suppresses the assistant-level notice.
                    stop_reason: if failed && has_tool_calls {
                        None
                    } else {
                        stop_reason.as_ref().and_then(tui_stop_reason)
                    },
                    error_message: error_message.clone(),
                });
            }
            for block in content {
                if let ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } = block
                {
                    items.push(app::TranscriptItem::ToolStart {
                        call_id: id.clone(),
                        name: name.clone(),
                        args: serde_json::to_string_pretty(arguments).unwrap_or_default(),
                    });
                    if failed {
                        let output = match stop_reason {
                            Some(StopReason::Aborted) => "Operation aborted".to_string(),
                            _ => error_message
                                .as_deref()
                                .filter(|message| !message.is_empty())
                                .unwrap_or("Error")
                                .to_string(),
                        };
                        items.push(app::TranscriptItem::ToolResult {
                            call_id: id.clone(),
                            is_error: true,
                            output,
                            truncation: None,
                            details: None,
                        });
                    }
                }
            }
        }
        AgentMessage::ToolResult {
            tool_call_id,
            is_error,
            ..
        } => {
            // Reuse the live bridge's result extraction (content blocks /
            // details.diff / stdout+stderr) and truncation metadata.
            let value = serde_json::to_value(message).unwrap_or(serde_json::Value::Null);
            items.push(app::TranscriptItem::ToolResult {
                call_id: tool_call_id.clone(),
                is_error: *is_error,
                output: crate::modes::agent_bridge::tool_result_text(&value),
                truncation: crate::modes::agent_bridge::tool_truncation(&value),
                details: crate::modes::agent_bridge::tool_details(&value),
            });
        }
        AgentMessage::BashExecution {
            command, output, ..
        } => {
            items.push(message_item("system", format!("$ {command}\n{output}")));
        }
        AgentMessage::CompactionSummary {
            summary,
            tokens_before,
            ..
        } => {
            items.push(message_item(
                "system",
                format!("[compaction] Compacted from {tokens_before} tokens\n\n{summary}"),
            ));
        }
        AgentMessage::BranchSummary { summary, .. } => {
            items.push(message_item(
                "system",
                format!("[branch summary]\n\n{summary}"),
            ));
        }
        AgentMessage::Custom {
            display, content, ..
        } => {
            // TS renders custom messages only when `display` is set; the Rust
            // TUI has no extension message renderer, so use a muted system line.
            if *display {
                let text = match content {
                    pi_agent_core::types::CustomContent::Text(s) => s.clone(),
                    pi_agent_core::types::CustomContent::Blocks(blocks) => texts(blocks),
                };
                if !text.is_empty() {
                    items.push(message_item("system", text));
                }
            }
        }
    }
}

fn message_item(role: &str, text: String) -> app::TranscriptItem {
    app::TranscriptItem::Message {
        role: role.to_string(),
        text,
        thinking: String::new(),
        stop_reason: None,
        error_message: None,
    }
}

/// Map a core stop reason to the TUI's renderable subset (TS `StopReason`
/// post-content notices: length/aborted/error only).
fn tui_stop_reason(reason: &pi_agent_core::pi_ai_types::StopReason) -> Option<app::StopReason> {
    use pi_agent_core::pi_ai_types::StopReason;
    match reason {
        StopReason::Length => Some(app::StopReason::Length),
        StopReason::Aborted => Some(app::StopReason::Aborted),
        StopReason::Error => Some(app::StopReason::Error),
        _ => None,
    }
}

/// TS `formatResumeCommand`: build the shell command that resumes the
/// current session. Returns `None` when stdout is not a TTY, when the
/// session is not persisted (in-memory), or when its file has not been
/// written to disk yet.
fn format_resume_command(session_manager: &SessionManager) -> Option<String> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    build_resume_command(session_manager)
}

/// TTY-independent part of [`format_resume_command`].
fn build_resume_command(session_manager: &SessionManager) -> Option<String> {
    if !session_manager.is_persisted() {
        return None;
    }
    if !session_manager.get_session_file()?.exists() {
        return None;
    }
    let mut args = vec![crate::config::APP_NAME.to_string()];
    if !session_manager.uses_default_session_dir() {
        args.push("--session-dir".to_string());
        args.push(quote_if_needed(
            &session_manager.get_session_dir().to_string_lossy(),
        ));
    }
    args.push("--session".to_string());
    args.push(session_manager.get_session_id().to_string());
    Some(args.join(" "))
}

/// TS `quoteIfNeeded`: leave a value unquoted when it contains only safe
/// shell characters, otherwise single-quote it and escape embedded quotes.
fn quote_if_needed(value: &str) -> String {
    let safe = !value.is_empty()
        && !value
            .chars()
            .any(|c| !c.is_ascii_alphanumeric() && !"_-./~:@".contains(c));
    if safe {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn restore_terminal() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::cursor::Show,
    );
    let _ = crossterm::terminal::disable_raw_mode();
}

// ============================================================================
// Theme setting resolution (TS `theme.ts` parseAutoThemeSetting /
// resolveThemeSetting)
// ============================================================================

/// TS `parseAutoThemeSetting`: `"lightTheme/darkTheme"` (exactly one `/`,
/// both sides non-empty) is an auto theme setting.
fn parse_auto_theme_setting(setting: &str) -> Option<(&str, &str)> {
    let mut parts = setting.splitn(3, '/');
    let light = parts.next()?;
    let dark = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let light = light.trim();
    let dark = dark.trim();
    if light.is_empty() || dark.is_empty() {
        None
    } else {
        Some((light, dark))
    }
}

/// TS `resolveThemeSetting`: auto setting resolves through the detected
/// terminal theme; a setting containing `/` that is not a valid auto pair
/// means "no explicit theme" (undefined); anything else is used verbatim.
fn resolve_theme_setting(
    setting: Option<&str>,
    terminal_theme: pi_tui::detect::TerminalTheme,
) -> Option<String> {
    let setting = setting?;
    if let Some((light, dark)) = parse_auto_theme_setting(setting) {
        return Some(
            match terminal_theme {
                pi_tui::detect::TerminalTheme::Light => light,
                pi_tui::detect::TerminalTheme::Dark => dark,
            }
            .to_string(),
        );
    }
    if setting.contains('/') {
        return None;
    }
    Some(setting.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn state() -> AppState {
        AppState::new(120, 80, Vec::new(), Vec::new())
    }

    /// Managed-tool prewarm statuses match TS `showManagedToolStatus`: info text
    /// verbatim, warnings prefixed with `Warning: `.
    #[test]
    fn managed_tool_status_text_prefixes_warnings() {
        let info = crate::utils::tools_manager::ToolStatus {
            warning: false,
            message: "ripgrep not found. Downloading...".to_string(),
        };
        assert_eq!(
            managed_tool_status_text(&info),
            "ripgrep not found. Downloading..."
        );

        let warning = crate::utils::tools_manager::ToolStatus {
            warning: true,
            message: "fd not found. Offline mode enabled, skipping download.".to_string(),
        };
        assert_eq!(
            managed_tool_status_text(&warning),
            "Warning: fd not found. Offline mode enabled, skipping download."
        );
    }

    /// A connection/auth error can arrive with no text or thinking content.
    /// TS creates the assistant component on `message_start` and renders
    /// `Error: <message>` on `message_end`; the bridge must produce the same
    /// row instead of leaving the error invisible.
    #[tokio::test]
    async fn empty_assistant_error_creates_visible_error_row() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::MessageEnd {
            text: String::new(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Error),
            error_message: Some("connection refused".into()),
            failed_tool_calls: vec![],
            retry_attempt: 0,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        let message = state.model.messages.last().expect("assistant row");
        assert_eq!(message.role, "assistant");
        assert!(message.text.is_empty());
        assert_eq!(message.stop_reason, Some(pi_tui::app::StopReason::Error));
        assert_eq!(message.error_message.as_deref(), Some("connection refused"));
    }

    /// The explicit start event and the first text delta must not create two
    /// assistant rows (TS has one `AssistantMessageComponent` per message).
    #[tokio::test]
    async fn assistant_start_and_text_delta_share_one_row() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::TextDelta("hello".into())).unwrap();
        tx.send(BE::MessageEnd {
            text: "hello".into(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Stop),
            error_message: None,
            failed_tool_calls: vec![],
            retry_attempt: 0,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        assert_eq!(state.model.messages.len(), 1);
        assert_eq!(state.model.messages[0].role, "assistant");
        assert_eq!(state.model.messages[0].text, "hello");
        assert_eq!(state.model.messages[0].stop_reason, None);
    }

    /// A mid-stream transport error may arrive with an empty terminal payload.
    /// TS keeps the already streamed output; the TUI must not erase it and
    /// must still append the provider error notice.
    #[tokio::test]
    async fn empty_terminal_error_keeps_streamed_partial_text() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::TextDelta("partial output".into())).unwrap();
        tx.send(BE::MessageEnd {
            text: String::new(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Error),
            error_message: Some("connection reset".into()),
            failed_tool_calls: vec![],
            retry_attempt: 0,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        let message = state.model.messages.last().expect("assistant row");
        assert_eq!(message.text, "partial output");
        assert_eq!(message.stop_reason, Some(pi_tui::app::StopReason::Error));
        assert_eq!(message.error_message.as_deref(), Some("connection reset"));
    }

    /// TS marks pending tool components failed (and suppresses the
    /// assistant-level error notice) when an errored assistant message
    /// contains tool calls.
    #[tokio::test]
    async fn failed_tool_call_error_marks_tool_row_instead_of_assistant_notice() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::TextDelta("partial text".into())).unwrap();
        tx.send(BE::MessageEnd {
            text: String::new(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Error),
            error_message: Some("stream reset".into()),
            failed_tool_calls: vec![(
                "call-1".into(),
                "bash".into(),
                "{\"command\":\"echo hi\"}".into(),
            )],
            retry_attempt: 0,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        let message = state.model.messages.last().expect("assistant row");
        assert_eq!(message.text, "partial text");
        assert_eq!(message.stop_reason, None, "assistant notice suppressed");
        assert_eq!(state.model.active_tools.len(), 1);
        let tool = &state.model.active_tools[0];
        assert_eq!(tool.call_id, "call-1");
        assert!(matches!(tool.state, pi_tui::app::ToolCallState::Failed));
        assert_eq!(tool.output, "stream reset");
    }

    /// TS replaces aborted messages with `Operation aborted` or
    /// `Aborted after N retry attempt(s)` based on `session.retryAttempt`.
    #[tokio::test]
    async fn abort_after_retry_uses_ts_wording() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::MessageEnd {
            text: "partial".into(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Aborted),
            error_message: Some("Request aborted by user".into()),
            failed_tool_calls: vec![],
            retry_attempt: 2,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        let message = state.model.messages.last().expect("assistant row");
        assert_eq!(message.text, "partial");
        assert_eq!(message.stop_reason, Some(pi_tui::app::StopReason::Aborted));
        assert_eq!(
            message.error_message.as_deref(),
            Some("Aborted after 2 retry attempts")
        );
    }

    /// Some providers only emit `Start` + `Done` (no text delta). TS applies
    /// the final message content on `message_end`; the TUI must update the row
    /// created at `message_start` instead of leaving it empty.
    #[tokio::test]
    async fn message_end_without_deltas_applies_final_text() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        use pi_agent_core::pi_ai_types::StopReason;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::MessageEnd {
            text: "Reply number 2".into(),
            thinking: String::new(),
            stop_reason: Some(StopReason::Stop),
            error_message: None,
            failed_tool_calls: vec![],
            retry_attempt: 0,
        })
        .unwrap();
        drop(tx);

        let mut state = state();
        while let Some(msg) = bridge_rx.recv().await {
            let _ = update(&mut state, Action::Agent(msg));
        }

        assert_eq!(state.model.messages.len(), 1);
        assert_eq!(state.model.messages[0].role, "assistant");
        assert_eq!(state.model.messages[0].text, "Reply number 2");
        assert_eq!(state.model.messages[0].stop_reason, None);
    }

    /// Persisted assistant errors with no content must survive session
    /// hydration; TS renders an `AssistantMessageComponent` for every
    /// assistant message, including an empty errored one.
    #[test]
    fn hydration_keeps_empty_assistant_error() {
        use pi_agent_core::pi_ai_types::{StopReason, Usage};

        let message = AgentMessage::Assistant {
            content: vec![],
            api: "test".into(),
            provider: "test".into(),
            model: "test".into(),
            usage: Usage::default(),
            stop_reason: Some(StopReason::Error),
            error_message: Some("401 unauthorized".into()),
            timestamp: 0,
        };
        let mut items = Vec::new();
        append_message_items(&mut items, &message);

        match items.as_slice() {
            [app::TranscriptItem::Message {
                role,
                text,
                stop_reason,
                error_message,
                ..
            }] => {
                assert_eq!(role, "assistant");
                assert!(text.is_empty());
                assert_eq!(*stop_reason, Some(pi_tui::app::StopReason::Error));
                assert_eq!(error_message.as_deref(), Some("401 unauthorized"));
            }
            other => panic!("expected one error message item, got {other:?}"),
        }
    }

    // ── 退出 resume 提示（对齐 TS `formatResumeCommand`）──────────────

    /// 持久化且会话文件已落盘、session-dir 非默认时：命令带 `--session-dir`
    /// （含空格需要 shell 引号）和 `--session <id>`。
    #[test]
    fn format_resume_command_includes_quoted_non_default_session_dir() {
        let root = tempfile::tempdir().unwrap();
        let session_dir = root.path().join("my sessions");
        let mgr = SessionManager::new(
            "/tmp/resume-proj",
            &session_dir.to_string_lossy(),
            None,
            true,
            None,
        );
        std::fs::write(mgr.get_session_file().unwrap(), "{}").unwrap();

        let command = build_resume_command(&mgr).unwrap();
        assert_eq!(
            command,
            format!(
                "pi-rs --session-dir '{}' --session {}",
                session_dir.display(),
                mgr.get_session_id()
            )
        );
    }

    /// 非持久化（内存）会话：没有可恢复的会话文件，返回 `None`。
    #[test]
    fn format_resume_command_none_when_not_persisted() {
        let mgr = SessionManager::new(
            "/tmp/resume-proj",
            "/tmp/resume-sessions",
            None,
            false,
            None,
        );
        assert_eq!(build_resume_command(&mgr), None);
    }

    /// 持久化但会话文件尚未写入：此时恢复命令无效，返回 `None`。
    #[test]
    fn format_resume_command_none_when_session_file_missing() {
        let root = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            "/tmp/resume-proj",
            &root.path().to_string_lossy(),
            None,
            true,
            None,
        );
        assert!(!mgr.get_session_file().unwrap().exists());
        assert_eq!(build_resume_command(&mgr), None);
    }

    /// `quoteIfNeeded`：安全字符集原样返回，其余单引号包裹并转义内嵌单引号。
    #[test]
    fn quote_if_needed_matches_shell_safe_set() {
        assert_eq!(quote_if_needed("/a/b-c_d.e~f:g@h1"), "/a/b-c_d.e~f:g@h1");
        assert_eq!(quote_if_needed("a b"), "'a b'");
        assert_eq!(quote_if_needed("it's"), "'it'\\''s'");
        assert_eq!(quote_if_needed(""), "''");
    }

    /// 首条 assistant 消息触发会话文件落盘，此后 resume 命令即可生成。
    /// 验证的是真实持久化路径（`append_message` → `persist_entry_str`），
    /// 而不是手工写文件——防止“会话没落盘所以提示永远不出现”的回归。
    #[test]
    fn assistant_message_persists_file_and_enables_resume_command() {
        let root = tempfile::tempdir().unwrap();
        let session_dir = root.path().join("sessions");
        let mut mgr = SessionManager::new(
            "/tmp/resume-proj",
            &session_dir.to_string_lossy(),
            None,
            true,
            None,
        );
        let session_file = mgr.get_session_file().unwrap().to_path_buf();
        assert!(!session_file.exists(), "首条 assistant 前不写文件");
        assert_eq!(build_resume_command(&mgr), None);

        mgr.append_message(serde_json::json!({"role": "assistant", "content": []}));

        assert!(session_file.exists(), "首条 assistant 后会话文件必须落盘");
        assert!(build_resume_command(&mgr).is_some());
    }

    // ── 恢复会话的转录重建（TS rebuildChatFromMessages）──────────────────

    /// user / assistant（含 toolCall）/ toolResult 依序变成：user 消息、
    /// assistant 消息、工具行、工具结果（按 call_id 回填）。
    #[test]
    fn transcript_items_rebuild_user_assistant_and_tool_rows() {
        let root = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::new(
            "/tmp/hydrate-proj",
            &root.path().to_string_lossy(),
            None,
            true,
            None,
        );
        mgr.append_message(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "run it"}],
            "timestamp": 0
        }));
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "on it"},
                {"type": "toolCall", "id": "tc-1", "name": "bash", "arguments": {"command": "ls"}}
            ],
            "api": "anthropic",
            "provider": "anthropic",
            "model": "claude",
            "usage": {},
            "stop_reason": "toolUse",
            "timestamp": 0
        }));
        mgr.append_message(serde_json::json!({
            "role": "toolResult",
            "tool_call_id": "tc-1",
            "tool_name": "bash",
            "content": [{"type": "text", "text": "file.txt\n"}],
            "details": {},
            "is_error": false,
            "timestamp": 0
        }));

        let items = transcript_items_from_entries(&mgr.build_context_entries());
        assert_eq!(
            items.len(),
            4,
            "user + assistant + tool start + tool result"
        );
        match &items[0] {
            app::TranscriptItem::Message { role, text, .. } => {
                assert_eq!(role, "user");
                assert_eq!(text, "run it");
            }
            other => panic!("expected user message, got {other:?}"),
        }
        match &items[1] {
            app::TranscriptItem::Message { role, text, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(text, "on it");
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
        match &items[2] {
            app::TranscriptItem::ToolStart {
                call_id,
                name,
                args,
            } => {
                assert_eq!(call_id, "tc-1");
                assert_eq!(name, "bash");
                assert!(args.contains("\"command\""));
            }
            other => panic!("expected tool start, got {other:?}"),
        }
        match &items[3] {
            app::TranscriptItem::ToolResult {
                call_id,
                is_error,
                output,
                ..
            } => {
                assert_eq!(call_id, "tc-1");
                assert!(!is_error);
                assert_eq!(output, "file.txt\n");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    /// abort/error 的 assistant 消息：其 toolCall 立即标记为失败结果（TS
    /// `renderSessionItems` 不再等 toolResult），不留下永远 pending 的工具行。
    #[test]
    fn transcript_items_mark_tools_failed_when_assistant_aborted() {
        let root = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::new(
            "/tmp/hydrate-proj",
            &root.path().to_string_lossy(),
            None,
            true,
            None,
        );
        mgr.append_message(serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "toolCall", "id": "tc-9", "name": "bash", "arguments": {}}
            ],
            "api": "anthropic",
            "provider": "anthropic",
            "model": "claude",
            "usage": {},
            "stop_reason": "aborted",
            "timestamp": 0
        }));

        let items = transcript_items_from_entries(&mgr.build_context_entries());
        assert_eq!(items.len(), 2, "tool start + synthetic failure result");
        match &items[1] {
            app::TranscriptItem::ToolResult {
                call_id,
                is_error,
                output,
                ..
            } => {
                assert_eq!(call_id, "tc-9");
                assert!(is_error);
                assert_eq!(output, "Operation aborted");
            }
            other => panic!("expected synthetic tool failure, got {other:?}"),
        }
    }

    // ── Esc 行为（对齐 TS onEscape：不退出，流式→中断+还原队列文本）──────

    /// Esc 流式中：不退出，立即停 spinner，返回带当前编辑器文本的
    /// AbortAndClearQueues（队列文本还原由后台任务完成）。
    #[test]
    fn esc_while_streaming_aborts_with_current_editor_text() {
        let mut s = state();
        s.model.is_streaming = true;
        s.model.input.set_value("half-typed");
        let key = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        let effects = handle_key(&mut s, key);
        assert!(!s.quit, "Esc 不能退出 TUI");
        assert!(!s.model.is_streaming, "UI 立即停止 spinner");
        assert_eq!(
            effects,
            vec![Effect::AbortAndClearQueues("half-typed".to_string())]
        );
    }

    /// Esc 空闲时（第一下/500ms 内第二下）：不退出、无副作用
    /// （TS 默认弹 tree/fork 选择器，本 port 未实现 → no-op）。
    #[test]
    fn esc_while_idle_does_not_quit() {
        let mut s = state();
        let key = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        let first = handle_key(&mut s, key);
        assert!(!s.quit, "第一下 Esc 不退出");
        assert_eq!(first, vec![]);
        let second = handle_key(&mut s, key);
        assert!(!s.quit, "双击 Esc 不退出（选择器未实现）");
        assert_eq!(second, vec![]);
    }

    /// Ctrl+B / Ctrl+F 是编辑器 readline 光标移动（TS `tui.editor.cursorLeft`
    /// = left/ctrl+b，`cursorRight` = right/ctrl+f），不是中止 bash。
    /// 回归防护：曾把 Ctrl+B 拦截成 `AbortBash`，导致 Ctrl+F 能用而 Ctrl+B
    /// 被吞掉；中止 bash 走 Esc（`session.abortBash`）。
    #[test]
    fn ctrl_b_and_ctrl_f_move_the_input_cursor() {
        let mut s = state();
        s.model.input.set_value("abc");
        assert_eq!(s.model.input.cursor_pos(), 3);
        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('b'), KM::CONTROL),
        );
        assert_eq!(
            s.model.input.cursor_pos(),
            2,
            "ctrl+b moves the cursor left"
        );
        assert!(effects.is_empty(), "ctrl+b is not an app-level effect");
        handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('f'), KM::CONTROL),
        );
        assert_eq!(
            s.model.input.cursor_pos(),
            3,
            "ctrl+f moves the cursor right"
        );
    }

    /// Ctrl+D 不再是 app 级退出键（拦截已移除，见 DEVIATIONS.md）：不再
    /// 退出，而是落到编辑器 readline 键位 delete-char-forward。回归防护：
    /// 防止重新加回 `app.exit` 拦截。
    #[test]
    fn ctrl_d_does_not_quit_and_deletes_forward() {
        let mut s = state();
        s.model.input.set_value("abcde");
        s.model.input.move_left();
        s.model.input.move_left(); // cursor 在 'c' 与 'd' 之间
        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('d'), KM::CONTROL),
        );
        assert!(!s.quit, "ctrl+d must not quit");
        assert!(effects.is_empty(), "ctrl+d is not an app-level effect");
        assert_eq!(
            s.model.input.value(),
            "abce",
            "ctrl+d deletes the char after the cursor"
        );
        s.model.input.clear();
        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('d'), KM::CONTROL),
        );
        assert!(!s.quit, "ctrl+d on empty input must not quit");
        assert!(effects.is_empty());
    }

    // ── 补全应用（对齐 TS applyCompletion）──────────────────────────────

    /// Enter 应用 slash 补全后**继续提交**（TS：`/` 前缀应用后 fall
    /// through 到 submit，执行命令）。
    #[test]
    fn enter_applies_slash_completion_then_submits() {
        let mut s = state();
        s.model
            .completer
            .set_commands(vec![pi_tui::CompletionCommand::new(
                "new",
                "Start a new session",
            )]);
        s.model.input.set_value("/n");
        s.model
            .completer
            .begin(pi_tui::components::CompletionTrigger::Slash, "/n", "n");
        s.model.completer.apply_results(
            1,
            vec![pi_tui::CompletionItem::new(
                "new",
                "new",
                "Start a new session",
            )],
        );
        assert!(s.model.completer.visible);
        let key = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );
        let effects = handle_key(&mut s, key);
        // "/new " 提交 → slash_command 清空输入并返回 NewSession 命令。
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::NewSession(None))]
        );
        assert_eq!(s.model.input.value(), "", "提交后输入被清空");
        assert!(!s.model.completer.visible);
    }

    /// 粘贴后接受 `@` 补全再提交：接受补全走的是 `set_value`（TS 的
    /// `applyCompletion` 直接改 lines、**不清粘贴表**），若清表，第二次 Enter
    /// 提交的就是 marker 原文而不是粘贴内容。
    #[test]
    fn accepting_a_completion_keeps_the_paste_registry() {
        let mut s = state();
        let big = "x".repeat(20_000);
        app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
        s.model.input.insert_str(" @src");
        s.model
            .completer
            .begin(pi_tui::components::CompletionTrigger::At, "@src", "src");
        s.model.completer.apply_results(
            1,
            vec![pi_tui::CompletionItem::new(
                "@src/main.rs",
                "main.rs",
                "src/main.rs",
            )],
        );
        assert!(s.model.completer.visible);

        let enter = || {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            )
        };
        // 第一次 Enter：应用 `@` 补全，不提交（TS `@` 分支）。
        let first = handle_key(&mut s, enter());
        assert_eq!(first, vec![], "@ 补全应用后不提交");
        let after_accept = s.model.input.expanded_value();
        assert!(
            after_accept.contains(&big),
            "接受补全后粘贴表必须仍在（expanded_value 应展开），实际: {:?}",
            &after_accept[..after_accept.len().min(60)]
        );

        // 第二次 Enter：提交，内容必须是展开后的原文。
        let effects = handle_key(&mut s, enter());
        let sent = effects
            .iter()
            .find_map(|e| match e {
                Effect::AgentCommand(AgentCmd::SendMessage(text)) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected a SendMessage effect, got {effects:?}"));
        assert!(
            sent.contains(&big),
            "提交内容必须含展开后的 20000 字符，实际: {:?}",
            &sent[..sent.len().min(80)]
        );
        assert!(
            !sent.contains("[paste #"),
            "marker 不能进提交内容: {sent:?}"
        );
    }

    /// 复现：粘贴大段文本后按 Enter，提交的必须是展开后的原文（不能是 marker）。
    #[test]
    fn paste_then_enter_never_submits_the_marker() {
        let big = "x".repeat(20_000);
        let enter = || {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            )
        };
        let extract = |effects: &[Effect]| -> Option<String> {
            effects.iter().find_map(|e| match e {
                Effect::AgentCommand(AgentCmd::SendMessage(text)) => Some(text.clone()),
                Effect::QueueSteer(text) | Effect::QueueFollowUp(text) => Some(text.clone()),
                _ => None,
            })
        };

        // 场景 A：真实循环入口（app::update(Msg::Paste)）后 Enter。
        {
            let mut s = state();
            app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
            assert_eq!(s.model.input.value(), "[paste #1 20000 chars]");
            let sent = extract(&handle_key(&mut s, enter()));
            assert_eq!(
                sent.as_deref().map(str::len),
                Some(big.len()),
                "A: 空闲提交必须展开, 实际 {sent:?}"
            );
        }

        // 场景 B：streaming 中 Enter（入 steering 队列）。
        {
            let mut s = state();
            app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
            s.model.is_streaming = true;
            let sent = extract(&handle_key(&mut s, enter()));
            assert_eq!(
                sent.as_deref().map(str::len),
                Some(big.len()),
                "B: 排队消息必须展开, 实际 {sent:?}"
            );
        }

        // 场景 C：压缩中 Enter（入 compaction 队列，提交时无 effect，检查队列）。
        {
            let mut s = state();
            app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
            s.model.is_compacting = true;
            let _ = handle_key(&mut s, enter());
            let queued = s.model.compaction_queue.first().map(|(t, _)| t.clone());
            assert_eq!(
                queued.as_deref().map(str::len),
                Some(big.len()),
                "C: compaction 队列必须展开, 实际 {queued:?}"
            );
        }

        // 场景 D：粘贴在已有文本之后（含前导空格），Enter 提交。
        {
            let mut s = state();
            s.model.input.set_value("look at this: ");
            app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
            let sent = extract(&handle_key(&mut s, enter()));
            assert!(
                sent.as_deref().is_some_and(|t| t.contains(&big)),
                "D: 前后文 + 粘贴必须展开, 实际 {:?}",
                sent.as_deref().map(|t| &t[..t.len().min(60)])
            );
        }

        // 场景 E：`/` 开头的内置命令 + 粘贴参数。
        {
            let mut s = state();
            s.model.input.set_value("/compact ");
            app::update(&mut s.model, pi_tui::Msg::Paste(big.clone()));
            let effects = handle_key(&mut s, enter());
            let leaked = format!("{effects:?}");
            assert!(
                !leaked.contains("[paste #"),
                "E: 命令参数不能把 marker 传下去, 实际 {leaked}"
            );
        }
    }

    /// Enter 应用 `@` 文件补全后**不提交**（对齐 TS：非 `/` 前缀应用后
    /// 停留编辑），且插入完整路径（从最后的 '@' 替换，不丢 @src/ 前缀、
    /// 不加强制空格）。
    #[test]
    fn enter_applies_at_completion_without_submitting() {
        let mut s = state();
        s.model.input.set_value("@src/mai");
        s.model
            .completer
            .begin(pi_tui::components::CompletionTrigger::At, "@src/mai", "mai");
        s.model.completer.apply_results(
            1,
            vec![pi_tui::CompletionItem::new(
                "@src/main.rs",
                "main.rs",
                "src/main.rs",
            )],
        );
        assert!(s.model.completer.visible);
        let key = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );
        let effects = handle_key(&mut s, key);
        assert_eq!(effects, vec![], "@ 补全应用后不提交消息");
        // TS @ 分支：文件加一个空格，目录不加（可继续补全）。
        assert_eq!(
            s.model.input.value(),
            "@src/main.rs ",
            "插入完整路径，文件后跟空格"
        );
        assert!(!s.model.completer.visible);
    }

    /// 补全弹窗打开时 Esc 只关弹窗，不触发 onEscape 链也不退出。
    #[test]
    fn esc_closes_completer_popup_without_quitting() {
        let mut s = state();
        s.model
            .completer
            .begin(pi_tui::components::CompletionTrigger::Slash, "", "");
        assert!(s.model.completer.visible);
        let key = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        let effects = handle_key(&mut s, key);
        assert!(!s.model.completer.visible, "Esc 关闭补全弹窗");
        assert!(!s.quit);
        assert_eq!(effects, vec![]);
    }

    // ── 补全解析（对齐 TS autocomplete.ts）─────────────────────────────

    /// slash 命令候选：fuzzy 过滤 + 值 = 命令名。
    #[tokio::test]
    async fn resolve_slash_completion_fuzzy_filters_commands() {
        let sources = CompletionSources {
            commands: std::sync::RwLock::new(vec![
                pi_tui::CompletionCommand::new("model", "Select model (opens selector UI)")
                    .with_argument_hint("<provider/model>"),
                pi_tui::CompletionCommand::new("new", "Start a new session"),
            ]),
            cwd: ".".into(),
        };
        let req = pi_tui::CompletionRequest {
            seq: 1,
            trigger: pi_tui::components::CompletionTrigger::Slash,
            prefix: "/mod".into(),
            query: "mod".into(),
            command: None,
            debounce_ms: 0,
            force: false,
        };
        let items = resolve_completion(&sources, &req).await;
        assert_eq!(items.len(), 1, "只有 model 匹配 mod: {items:?}");
        assert_eq!(items[0].value, "model");
        assert_eq!(items[0].label, "model", "label = name（不带 `/`）");
        assert_eq!(
            items[0].description, "<provider/model> — Select model (opens selector UI)",
            "argumentHint 折叠进描述"
        );
    }

    /// skill 命令补全：每个 skill 生成 `/skill:<name>` 命令（对齐 TS
    /// `skillCommandList`），insert_text 为 `skill:<name>`（不带 `/`）。
    #[test]
    fn skill_completion_commands_build_skill_slash_commands() {
        use crate::core::skills::{create_skill_source_info, Skill};
        let skills = vec![
            Skill {
                name: "review".into(),
                description: "Review the diff".into(),
                file_path: "/tmp/review/SKILL.md".into(),
                base_dir: "/tmp/review".into(),
                source_info: create_skill_source_info(
                    "/tmp/review/SKILL.md",
                    "/tmp/review",
                    "user",
                ),
                disable_model_invocation: false,
            },
            Skill {
                name: "test".into(),
                description: "Run tests".into(),
                file_path: "/tmp/test/SKILL.md".into(),
                base_dir: "/tmp/test".into(),
                source_info: create_skill_source_info("/tmp/test/SKILL.md", "/tmp/test", "user"),
                disable_model_invocation: false,
            },
        ];
        let cmds = skill_completion_commands(&skills);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].name, "skill:review");
        assert_eq!(cmds[0].display_label(), "skill:review");
        assert_eq!(cmds[0].description, "Review the diff");
        assert_eq!(cmds[1].name, "skill:test");
        assert_eq!(cmds[1].display_label(), "skill:test");
    }

    /// prompt template 命令补全：每个 template 生成 `/name` 命令（对齐 TS
    /// `templateCommands`）。
    #[test]
    fn template_completion_commands_build_template_slash_commands() {
        use crate::core::prompt_templates::{PromptSource, PromptTemplate};
        use pi_extension_api::source_info::create_source_info;
        let templates = vec![PromptTemplate {
            name: "fix".into(),
            description: "Fix the issue".into(),
            argument_hint: None,
            file_path: "/tmp/fix.md".into(),
            source: PromptSource::User,
            append: false,
            source_info: create_source_info(
                "/tmp/fix.md".into(),
                "local".into(),
                pi_extension_api::source_info::SourceScope::User,
                pi_extension_api::source_info::SourceOrigin::TopLevel,
                None,
            ),
        }];
        let cmds = template_completion_commands(&templates);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "fix");
        assert_eq!(cmds[0].display_label(), "fix");
        assert_eq!(cmds[0].description, "Fix the issue");
    }

    /// 命令参数补全：走命令注册的回调（对齐 TS getArgumentCompletions）。
    #[tokio::test]
    async fn resolve_argument_completion_calls_callback() {
        let f: pi_tui::ArgumentCompletionsFn = std::sync::Arc::new(|prefix: String| {
            Box::pin(async move {
                Some(vec![pi_tui::CompletionItem::new(
                    format!("openai/{prefix}"),
                    prefix.clone(),
                    "openai",
                )])
            })
        });
        let sources = CompletionSources {
            commands: std::sync::RwLock::new(vec![pi_tui::CompletionCommand::new(
                "model",
                "Select model (opens selector UI)",
            )
            .with_argument_hint("<provider/model>")
            .with_argument_completions(f)]),
            cwd: ".".into(),
        };
        let req = pi_tui::CompletionRequest {
            seq: 1,
            trigger: pi_tui::components::CompletionTrigger::Argument,
            prefix: "g".into(),
            query: "g".into(),
            command: Some("model".into()),
            debounce_ms: 0,
            force: false,
        };
        let items = resolve_completion(&sources, &req).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "openai/g");
    }

    /// 未注册参数补全的命令：返回空（对齐 TS getSuggestions 返回 null）。
    #[tokio::test]
    async fn resolve_argument_completion_missing_callback_returns_empty() {
        let sources = CompletionSources {
            commands: std::sync::RwLock::new(vec![pi_tui::CompletionCommand::new(
                "name",
                "Set session display name",
            )]),
            cwd: ".".into(),
        };
        let req = pi_tui::CompletionRequest {
            seq: 1,
            trigger: pi_tui::components::CompletionTrigger::Argument,
            prefix: "x".into(),
            query: "x".into(),
            command: Some("name".into()),
            debounce_ms: 0,
            force: false,
        };
        assert!(resolve_completion(&sources, &req).await.is_empty());
    }

    /// `/model` 参数补全：fuzzy 过滤可用模型（对齐 TS createFuzzyAutocompleteItems）。
    #[tokio::test]
    async fn model_argument_completions_fuzzy_filter_models() {
        let models = vec![
            pi_agent_core::pi_ai_types::Model {
                input_limits: None,
                prompt_cache: None,
                id: "gpt-4o".into(),
                name: "GPT-4o".into(),
                api: "openai".into(),
                provider: "openai".into(),
                base_url: "http://localhost".into(),
                reasoning: false,
                thinking_level_map: None,
                input: vec!["text".into()],
                cost: pi_agent_core::pi_ai_types::ModelCost::default(),
                context_window: 128000,
                max_tokens: 4096,
                sampling_params: None,
                headers: None,
                compat: None,
            },
            pi_agent_core::pi_ai_types::Model {
                input_limits: None,
                prompt_cache: None,
                id: "gpt-4o-mini".into(),
                name: "GPT-4o mini".into(),
                api: "openai".into(),
                provider: "openai".into(),
                base_url: "http://localhost".into(),
                reasoning: false,
                thinking_level_map: None,
                input: vec!["text".into()],
                cost: pi_agent_core::pi_ai_types::ModelCost::default(),
                context_window: 128000,
                max_tokens: 4096,
                sampling_params: None,
                headers: None,
                compat: None,
            },
        ];
        let f = model_argument_completions(Arc::new(std::sync::RwLock::new(models)));
        let items = f("gpt-4o-m".to_string()).await.expect("模型补全");
        assert_eq!(items.len(), 1, "gpt-4o-m 只匹配 gpt-4o-mini: {items:?}");
        assert_eq!(items[0].value, "openai/gpt-4o-mini");
    }

    /// The `/model` completion reads the shared snapshot on every request, so
    /// a `/login` that refreshes it becomes visible without restarting. Guards
    /// the startup-snapshot regression.
    #[tokio::test]
    async fn model_argument_completions_reflects_live_snapshot() {
        let snapshot: CompletionModelSnapshot = Arc::new(std::sync::RwLock::new(Vec::new()));
        let f = model_argument_completions(snapshot.clone());
        assert!(f(String::new()).await.is_none(), "空快照 → 无补全");
        *snapshot.write().expect("snapshot write") = vec![pi_agent_core::pi_ai_types::Model {
            input_limits: None,
            prompt_cache: None,
            id: "kimi-k2".into(),
            name: "Kimi K2".into(),
            api: "openai-completions".into(),
            provider: "opencode-go".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".into()],
            cost: pi_agent_core::pi_ai_types::ModelCost::default(),
            context_window: 128000,
            max_tokens: 4096,
            sampling_params: None,
            headers: None,
            compat: None,
        }];
        let items = f(String::new()).await.expect("刷新后可见");
        assert_eq!(items[0].value, "opencode-go/kimi-k2");
    }

    #[test]
    fn theme_defaults_to_dark() {
        assert_eq!(state().model.theme.name, "dark");
    }

    #[test]
    fn theme_command_without_args_opens_selector() {
        let mut s = state();
        let effects = slash_command(&mut s, "/theme");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::OpenThemeSelector {
                current: "dark".to_string(),
            })]
        );
        assert_eq!(
            s.model.theme.name, "dark",
            "selector previews, no forced toggle"
        );
    }

    #[test]
    fn theme_command_sets_named_theme_explicitly() {
        let mut s = state();
        slash_command(&mut s, "/theme light");
        assert_eq!(s.model.theme.name, "light");
        slash_command(&mut s, "/theme dark");
        assert_eq!(s.model.theme.name, "dark");
        // Prefix matching also works: `/theme lig` matches "light".
        slash_command(&mut s, "/theme lig");
        assert_eq!(s.model.theme.name, "light");
        // Case-insensitive: args are lowercased before matching.
        slash_command(&mut s, "/theme D");
        assert_eq!(s.model.theme.name, "dark");
        // A full name + junk does not match (prefix must be a real prefix).
        slash_command(&mut s, "/theme lightx");
        assert_eq!(s.model.theme.name, "dark", "non-prefix stays dark");
        assert!(
            s.model
                .messages
                .iter()
                .any(|m| m.role == "system" && m.text.contains("Unknown theme")),
            "lightx reports a usage notice"
        );
    }

    #[test]
    fn theme_command_reports_unknown_theme() {
        let mut s = state();
        slash_command(&mut s, "/theme solarized");
        // Theme is untouched and a usage notice is pushed.
        assert_eq!(s.model.theme.name, "dark");
        assert!(
            s.model
                .messages
                .iter()
                .any(|m| m.role == "system" && m.text.contains("Unknown theme")),
            "unknown theme reports a usage notice"
        );
    }

    // ============================================================
    // Interactive selectors + thinking streaming
    // ============================================================

    fn down() -> crossterm::event::KeyEvent {
        key(crossterm::event::KeyCode::Down, KM::NONE)
    }
    fn up() -> crossterm::event::KeyEvent {
        key(crossterm::event::KeyCode::Up, KM::NONE)
    }
    fn enter() -> crossterm::event::KeyEvent {
        key(crossterm::event::KeyCode::Enter, KM::NONE)
    }
    fn esc() -> crossterm::event::KeyEvent {
        key(crossterm::event::KeyCode::Esc, KM::NONE)
    }

    fn model_selector_state() -> SelectorState {
        SelectorState::model(
            vec![
                ModelChoice {
                    provider: "openai".into(),
                    id: "gpt-4o".into(),
                    scoped: false,
                    current: false,
                    default: false,
                },
                ModelChoice {
                    provider: "anthropic".into(),
                    id: "claude-sonnet".into(),
                    scoped: false,
                    current: true,
                    default: false,
                },
                ModelChoice {
                    provider: "openai".into(),
                    id: "gpt-4o-mini".into(),
                    scoped: false,
                    current: false,
                    default: true,
                },
            ],
            None,
        )
    }

    /// Ctrl+L opens the model selector (TS `app.model.select`) instead of
    /// clearing the screen; Ctrl+T toggles thinking visibility; Shift+Tab
    /// cycles thinking (TS keybindings).
    #[test]
    fn ctrl_l_ctrl_t_and_shift_tab_match_ts_bindings() {
        let mut s = state();
        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('l'), KM::CONTROL),
        );
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(None))]
        );

        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('t'), KM::CONTROL),
        );
        assert!(s.model.hide_thinking, "Ctrl+T hides thinking blocks");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetHideThinkingBlock(true))]
        );
        let effects = handle_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('t'), KM::CONTROL),
        );
        assert!(!s.model.hide_thinking, "second Ctrl+T shows them again");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetHideThinkingBlock(false))]
        );

        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::BackTab, KM::SHIFT));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::CycleThinkingLevel)]
        );

        let effects = handle_key(
            &mut s,
            key(
                crossterm::event::KeyCode::Char('P'),
                KM::CONTROL | KM::SHIFT,
            ),
        );
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::CycleModel(
                "previous".into()
            ))]
        );
    }

    /// Model selector: search, Tab scope toggle, Enter selects, Ctrl+S sets
    /// the default, Esc closes without an effect.
    #[test]
    fn model_selector_key_flow_emits_selection_effects() {
        let mut s = state();
        open_selector(&mut s, model_selector_state());
        assert!(matches!(s.model.mode, pi_tui::AppMode::Panel { .. }));

        // Current model is preselected; move down selects the next entry.
        let first = s
            .selector
            .as_ref()
            .and_then(SelectorState::selected_item)
            .map(|i| i.value.clone())
            .expect("selected");
        assert_eq!(first, "anthropic/claude-sonnet");
        handle_selector_key(&mut s, down());
        let second = s
            .selector
            .as_ref()
            .and_then(SelectorState::selected_item)
            .map(|i| i.value.clone())
            .expect("selected");
        let effects = handle_selector_key(&mut s, enter());
        assert!(s.selector.is_none(), "Enter closes the selector");
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
        let (provider, id) = second.split_once('/').expect("provider/id");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetModel(
                provider.to_string(),
                id.to_string()
            ))]
        );

        // Ctrl+S selects and persists as default.
        open_selector(&mut s, model_selector_state());
        handle_selector_key(&mut s, down());
        let effects = handle_selector_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('s'), KM::CONTROL),
        );
        assert!(matches!(
            effects.as_slice(),
            [Effect::AgentCommand(AgentCmd::SetDefaultModel(provider, id))]
                if provider == "openai" && id == "gpt-4o-mini"
        ));

        // Search filters the list; Esc cancels.
        open_selector(&mut s, model_selector_state());
        for c in "mini".chars() {
            handle_selector_key(&mut s, key(crossterm::event::KeyCode::Char(c), KM::NONE));
        }
        assert_eq!(
            s.selector
                .as_ref()
                .and_then(SelectorState::selected_item)
                .map(|i| i.value.clone())
                .as_deref(),
            Some("openai/gpt-4o-mini")
        );
        let effects = handle_selector_key(&mut s, esc());
        assert!(effects.is_empty());
        assert!(s.selector.is_none());
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
    }

    /// Thinking selector: Enter sets session level, Ctrl+S persists default.
    #[test]
    fn thinking_selector_key_flow_emits_level_effects() {
        let mut s = state();
        let levels = ["off", "low", "medium", "high"]
            .iter()
            .map(|l| (*l).to_string())
            .collect::<Vec<_>>();
        open_selector(
            &mut s,
            SelectorState::thinking("medium", &levels, Some("medium")),
        );
        assert_eq!(
            s.selector
                .as_ref()
                .and_then(SelectorState::selected_item)
                .map(|i| i.value.clone())
                .as_deref(),
            Some("medium")
        );
        handle_selector_key(&mut s, down());
        let effects = handle_selector_key(&mut s, enter());
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetThinkingLevel(
                "high".to_string()
            ))]
        );
        open_selector(
            &mut s,
            SelectorState::thinking("medium", &levels, Some("medium")),
        );
        handle_selector_key(&mut s, up());
        let effects = handle_selector_key(
            &mut s,
            key(crossterm::event::KeyCode::Char('s'), KM::CONTROL),
        );
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetDefaultThinkingLevel(
                "low".to_string()
            ))]
        );
    }

    /// Theme selector previews on navigation, restores on Esc, persists on
    /// Enter.
    #[test]
    fn theme_selector_previews_restores_and_persists() {
        let mut s = state();
        open_selector(&mut s, SelectorState::theme("dark"));
        handle_selector_key(&mut s, down());
        assert_eq!(s.model.theme.name, "light", "navigation previews theme");
        handle_selector_key(&mut s, esc());
        assert_eq!(s.model.theme.name, "dark", "Esc restores original theme");
        assert!(s.selector.is_none());

        open_selector(&mut s, SelectorState::theme("dark"));
        handle_selector_key(&mut s, down());
        let effects = handle_selector_key(&mut s, enter());
        assert_eq!(s.model.theme.name, "light");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetThemeSetting(
                "light".to_string()
            ))]
        );
    }

    /// Settings selector: Enter / Left / Right cycle the highlighted setting
    /// and return the persistence effect; the panel label updates immediately.
    #[test]
    fn settings_selector_cycles_settings_with_effects() {
        let mut s = state();
        open_selector(
            &mut s,
            SelectorState::settings(vec![
                SelectorItem::setting(
                    "autocompact",
                    "Auto-compact",
                    "Automatically compact context",
                    &["true", "false"],
                    "true",
                ),
                SelectorItem::setting("theme", "Theme", "Color theme", &["dark", "light"], "dark"),
            ]),
        );
        let effects = handle_selector_key(&mut s, enter());
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::UpdateSetting {
                id: "autocompact".to_string(),
                value: "false".to_string(),
            })]
        );
        handle_selector_key(&mut s, down());
        let effects = handle_selector_key(&mut s, key(crossterm::event::KeyCode::Right, KM::NONE));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::UpdateSetting {
                id: "theme".to_string(),
                value: "light".to_string(),
            })]
        );
        let effects = handle_selector_key(&mut s, key(crossterm::event::KeyCode::Left, KM::NONE));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::UpdateSetting {
                id: "theme".to_string(),
                value: "dark".to_string(),
            })]
        );
        assert!(s.selector.is_some(), "settings stays open while changing");
    }

    /// Session selector: Enter resumes the highlighted session.
    #[test]
    fn session_selector_enter_resumes_selected_session() {
        let mut s = state();
        open_selector(
            &mut s,
            SelectorState::session(vec![SessionChoice {
                id: "sess-1".into(),
                name: Some("first".into()),
                path: "/tmp/s1.jsonl".into(),
                modified: "2026-01-01 10:00".into(),
                message_count: 2,
                first_message: "hello".into(),
                all_messages_text: "hello world".into(),
                cwd: "/tmp".into(),
                current: false,
            }]),
        );
        for c in "world".chars() {
            handle_selector_key(&mut s, key(crossterm::event::KeyCode::Char(c), KM::NONE));
        }
        let effects = handle_selector_key(&mut s, enter());
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::ResumeList(Some(
                "sess-1".to_string()
            )))]
        );
        assert!(s.selector.is_none());
    }

    /// Slash commands route to the selector/open effects and exact-match
    /// behavior expected by TS.
    #[test]
    fn slash_commands_open_interactive_selectors() {
        let mut s = state();
        assert_eq!(
            slash_command(&mut s, "/model"),
            vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(None))]
        );
        assert_eq!(
            slash_command(&mut s, "/model gpt-4o"),
            vec![Effect::AgentCommand(AgentCmd::OpenModelSelector(Some(
                "gpt-4o".to_string()
            )))]
        );
        assert_eq!(
            slash_command(&mut s, "/thinking"),
            vec![Effect::AgentCommand(AgentCmd::OpenThinkingSelector(None))]
        );
        assert_eq!(
            slash_command(&mut s, "/thinking high"),
            vec![Effect::AgentCommand(AgentCmd::OpenThinkingSelector(Some(
                "high".to_string()
            )))]
        );
        assert_eq!(
            slash_command(&mut s, "/settings"),
            vec![Effect::AgentCommand(AgentCmd::OpenSettingsSelector)]
        );
        assert_eq!(
            slash_command(&mut s, "/resume"),
            vec![Effect::AgentCommand(AgentCmd::OpenSessionSelector)]
        );
        assert_eq!(
            slash_command(&mut s, "/resume abc"),
            vec![Effect::AgentCommand(AgentCmd::ResumeList(Some(
                "abc".to_string()
            )))]
        );
    }

    /// Thinking deltas from the bridge become StreamThinking messages and
    /// land in the assistant row before MessageEnd.
    #[tokio::test]
    async fn bridge_forwards_thinking_delta_to_tui() {
        use crate::modes::agent_bridge::AgentEvent as BE;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut bridge_rx = spawn_agent_bridge_task(rx);
        tx.send(BE::AssistantMessageStart).unwrap();
        tx.send(BE::ThinkingDelta("step one".into())).unwrap();
        tx.send(BE::ThinkingDelta(" and two".into())).unwrap();
        drop(tx);
        let mut state = state();
        let mut saw_stream_thinking = false;
        while let Some(msg) = bridge_rx.recv().await {
            if matches!(msg, pi_tui::Msg::StreamThinking(_)) {
                saw_stream_thinking = true;
            }
            let _ = update(&mut state, Action::Agent(msg));
        }
        assert!(saw_stream_thinking, "bridge emits StreamThinking");
        let message = state.model.messages.last().expect("assistant row");
        assert_eq!(message.thinking, "step one and two");
    }

    // ============================================================
    // 消息排队对齐（TS handleSubmit / handleFollowUp / handleDequeue /
    // queueCompactionMessage / flushCompactionQueue）
    // ============================================================

    fn key(
        code: crossterm::event::KeyCode,
        mods: crossterm::event::KeyModifiers,
    ) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, mods)
    }

    use crossterm::event::KeyModifiers as KM;

    /// Alt+Enter streaming：按键时刻排 follow-up 队列（TS
    /// prompt(followUp)），不推用户气泡（气泡由 bridge 的
    /// MessageStart(User) 画）。
    #[test]
    fn alt_enter_while_streaming_queues_follow_up() {
        let mut s = state();
        s.model.is_streaming = true;
        s.model.input.set_value("later");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::ALT));
        assert_eq!(effects, vec![Effect::QueueFollowUp("later".into())]);
        assert_eq!(s.model.input.value(), "", "编辑器清空");
        assert!(s.model.is_streaming, "仍处于 streaming");
        assert_eq!(
            s.model.pending_follow_up,
            vec!["later"],
            "pending 区立即显示"
        );
        assert!(
            s.model.messages.is_empty(),
            "排队消息不进气泡（TS：被消费后才进转录）"
        );
    }

    /// Alt+Enter 空闲：等同 Enter（完整提交路径）。
    #[test]
    fn alt_enter_when_idle_submits_like_enter() {
        let mut s = state();
        s.model.input.set_value("hello");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::ALT));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SendMessage("hello".into()))]
        );
        assert!(s.model.is_streaming);
        assert_eq!(s.model.input.value(), "");
    }

    /// Alt+Enter 空闲 + 命令文本：走完整提交路径（TS onSubmit 含命令路由）。
    #[test]
    fn alt_enter_when_idle_routes_slash_commands() {
        let mut s = state();
        s.model.input.set_value("/name bot");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::ALT));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::SetSessionName("bot".into()))]
        );
    }

    /// Alt+Enter 压缩中：入 compaction 队列（followUp 模式，TS
    /// queueCompactionMessage(text, "followUp")）。
    #[test]
    fn alt_enter_during_compaction_queues_compaction_message() {
        let mut s = state();
        s.model.is_compacting = true;
        s.model.input.set_value("after compaction");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::ALT));
        assert_eq!(effects, vec![]);
        assert_eq!(
            s.model.compaction_queue,
            vec![("after compaction".to_string(), true)]
        );
        assert_eq!(s.model.input.value(), "");
    }

    /// Enter streaming：按键时刻排 steering 队列（TS prompt(steer)），
    /// 不推气泡。
    #[test]
    fn enter_while_streaming_queues_steering_without_bubble() {
        let mut s = state();
        s.model.is_streaming = true;
        s.model.input.set_value("steer me");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::NONE));
        assert_eq!(effects, vec![Effect::QueueSteer("steer me".into())]);
        assert_eq!(s.model.input.value(), "");
        assert!(s.model.is_streaming);
        assert_eq!(s.model.pending_steering, vec!["steer me"]);
        assert!(s.model.messages.is_empty(), "排队消息不进气泡");
    }

    /// Enter 压缩中：入 compaction 队列（steer 模式，TS
    /// queueCompactionMessage(text, "steer")，压缩结束后 flush）。
    #[test]
    fn enter_during_compaction_queues_compaction_message() {
        let mut s = state();
        s.model.is_compacting = true;
        s.model.input.set_value("x");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::NONE));
        assert_eq!(effects, vec![], "压缩中入队是纯 UI 操作，无 effect");
        assert_eq!(s.model.compaction_queue, vec![("x".to_string(), false)]);
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "Queued message for after compaction"));
    }

    /// Enter 压缩中 + 扩展命令：立即执行（TS isCompacting 分支里
    /// isExtensionCommand → session.prompt 立即执行）。
    #[test]
    fn enter_during_compaction_runs_extension_command_immediately() {
        let mut s = state();
        s.model.is_compacting = true;
        s.ext_commands = vec!["myext".into()];
        s.model.input.set_value("/myext run");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::NONE));
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::ExtensionCommand(
                "myext".into(),
                "run".into()
            ))]
        );
    }

    /// Alt+Up：按 TS getAllQueuedMessages 顺序（session steering +
    /// compaction steer，然后 session follow-up + compaction follow-up）
    /// 取回全部排队文本合并进编辑器，并清空队列。
    #[test]
    fn alt_up_restores_all_queued_in_ts_order() {
        let mut s = state();
        s.model.pending_steering = vec!["a".into()];
        s.model.compaction_queue = vec![("c".into(), false), ("f".into(), true)];
        s.model.pending_follow_up = vec!["b".into()];
        s.model.input.set_value("draft");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Up, KM::ALT));
        assert_eq!(effects, vec![Effect::ClearAgentQueues]);
        // queuedText = "a\n\nc\n\nb\n\nf"；combined = [queuedText,
        // current].filter(trim).join("\n\n")。
        assert_eq!(s.model.input.value(), "a\n\nc\n\nb\n\nf\n\ndraft");
        assert!(s.model.pending_steering.is_empty());
        assert!(s.model.pending_follow_up.is_empty());
        assert!(s.model.compaction_queue.is_empty());
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text.contains("Restored 4 queued messages")));
    }

    /// Alt+Up 无排队：状态提示，不动编辑器，无 effect。
    #[test]
    fn alt_up_without_queued_shows_status_only() {
        let mut s = state();
        s.model.input.set_value("keep");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Up, KM::ALT));
        assert_eq!(effects, vec![]);
        assert_eq!(
            s.model.input.value(),
            "keep",
            "无排队时编辑器不动（TS 提前 return）"
        );
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "No queued messages to restore"));
    }

    /// Shift+Enter 仍然是换行（TS tui.input.newLine）。
    #[test]
    fn shift_enter_inserts_newline() {
        let mut s = state();
        s.model.input.set_value("one");
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Enter, KM::SHIFT));
        assert_eq!(effects, vec![]);
        assert_eq!(s.model.input.value(), "one\n");
    }

    /// Esc 压缩中：中止压缩（TS compaction_start 把 onEscape 换成
    /// abortCompaction），优先于其他分支。
    #[test]
    fn esc_during_compaction_aborts_compaction() {
        let mut s = state();
        s.model.is_compacting = true;
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Esc, KM::NONE));
        assert_eq!(effects, vec![Effect::AbortCompaction]);
        assert!(!s.quit);
    }

    /// QueueUpdate 事件 → pending 显示数据更新（TS
    /// updatePendingMessagesDisplay）。
    #[test]
    fn queue_update_msg_updates_pending_display() {
        let mut s = state();
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::SetPendingQueues {
                steering: vec!["s1".into()],
                follow_up: vec!["f1".into()],
            }),
        );
        assert_eq!(s.model.pending_steering, vec!["s1"]);
        assert_eq!(s.model.pending_follow_up, vec!["f1"]);
    }

    /// QueueCompactionMessage 消息 → 入 compaction 队列 + 状态提示。
    #[test]
    fn queue_compaction_message_msg_enqueues_and_notifies() {
        let mut s = state();
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::QueueCompactionMessage {
                text: "held".into(),
                follow_up: false,
            }),
        );
        assert_eq!(s.model.compaction_queue, vec![("held".to_string(), false)]);
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "Queued message for after compaction"));
    }

    /// CompactionEnd → is_compacting 复位 + flush 排队消息（TS
    /// compaction_end → flushCompactionQueue；aborted 时也 flush）。
    #[test]
    fn compaction_end_flushes_compaction_queue() {
        let mut s = state();
        s.model.is_compacting = true;
        s.model.compaction_queue = vec![("x".into(), false)];
        let outcome = update(
            &mut s,
            Action::Agent(pi_tui::Msg::CompactionEnd {
                will_retry: false,
                aborted: false,
                manual: false,
                error_message: None,
            }),
        );
        assert!(!s.model.is_compacting);
        assert!(s.model.compaction_queue.is_empty());
        assert_eq!(
            outcome.effects,
            vec![Effect::AgentCommand(AgentCmd::FlushCompactionQueue {
                messages: vec![("x".to_string(), false)],
                will_retry: false,
            })]
        );
    }

    /// CompactionStart/End → 压缩状态标签数据（TS CompactionStatusIndicator）。
    #[test]
    fn compaction_start_end_toggle_indicator() {
        let mut s = state();
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::CompactionStart {
                manual: false,
                overflow: true,
            }),
        );
        assert!(s.model.is_compacting);
        assert!(!s.model.compaction_manual);
        assert!(s.model.compaction_overflow);
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::CompactionEnd {
                will_retry: false,
                aborted: true,
                manual: false,
                error_message: None,
            }),
        );
        assert!(!s.model.is_compacting);
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "Auto-compaction cancelled"));
    }

    /// /new 清空 pending 显示与 compaction 队列（TS
    /// renderCurrentSessionState）。
    #[test]
    fn new_session_clears_pending_and_compaction_queues() {
        let mut s = state();
        s.model.pending_steering = vec!["a".into()];
        s.model.compaction_queue = vec![("c".into(), true)];
        s.model.is_compacting = true;
        slash_command(&mut s, "/new");
        assert!(s.model.pending_steering.is_empty());
        assert!(s.model.compaction_queue.is_empty());
        assert!(!s.model.is_compacting);
    }

    // ============================================================
    // /compact 与 provider 重试显示（TS handleCompactCommand /
    // RetryStatusIndicator / abortRetry）
    // ============================================================

    /// /compact：Effect::Compact（无参）。
    #[test]
    fn compact_command_routes_effect() {
        let mut s = state();
        let effects = slash_command(&mut s, "/compact");
        assert_eq!(effects, vec![Effect::Compact { instructions: None }]);
    }

    /// /compact 带自定义指令：Effect::Compact(Some(...))。
    #[test]
    fn compact_command_with_instructions() {
        let mut s = state();
        let effects = slash_command(&mut s, "/compact focus on the auth module");
        assert_eq!(
            effects,
            vec![Effect::Compact {
                instructions: Some("focus on the auth module".into()),
            }]
        );
    }

    /// /compact 指令前后空白被 trim（TS `text.slice(9).trim()`）。
    #[test]
    fn compact_command_trims_instructions() {
        let mut s = state();
        let effects = slash_command(&mut s, "/compact   focus on the auth module  ");
        assert_eq!(
            effects,
            vec![Effect::Compact {
                instructions: Some("focus on the auth module".into()),
            }]
        );
        // 只有空白的指令等于无自定义指令。
        let mut s = state();
        let effects = slash_command(&mut s, "/compact   ");
        assert_eq!(effects, vec![Effect::Compact { instructions: None }]);
    }

    /// /compact 在压缩中同样路由（TS 内建命令先于 isCompacting 分支）。
    #[test]
    fn compact_command_works_during_compaction() {
        let mut s = state();
        s.model.is_compacting = true;
        let effects = slash_command(&mut s, "/compact");
        assert_eq!(effects, vec![Effect::Compact { instructions: None }]);
    }

    /// 自动重试退避中：Esc = 中止重试（TS auto_retry_start 替换 onEscape）。
    #[test]
    fn esc_during_auto_retry_aborts_retry() {
        let mut s = state();
        s.model.retry_status = Some(pi_tui::app::RetryStatus {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 2000,
            started_at: Instant::now(),
            esc_aborts: true,
        });
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Esc, KM::NONE));
        assert_eq!(effects, vec![Effect::AbortRetry]);
        assert!(!s.quit);
    }

    /// 压缩重试倒计时中：Esc 仍走 abortCompaction（TS
    /// summarization_retry_scheduled 不替换 onEscape）。
    #[test]
    fn esc_during_summarization_retry_aborts_compaction() {
        let mut s = state();
        s.model.is_compacting = true;
        s.model.retry_status = Some(pi_tui::app::RetryStatus {
            attempt: 2,
            max_attempts: 3,
            delay_ms: 4000,
            started_at: Instant::now(),
            esc_aborts: false,
        });
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Esc, KM::NONE));
        assert_eq!(effects, vec![Effect::AbortCompaction]);
    }

    /// AutoRetryStart → 倒计时状态；AutoRetryEnd → 清除；失败时错误提示
    /// （TS auto_retry_end 仅最终失败时 showError）。
    #[test]
    fn retry_events_drive_countdown_and_error() {
        let mut s = state();
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::RetryCountdown {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 2000,
                error_message: None,
                esc_aborts: true,
            }),
        );
        let rs = s.model.retry_status.as_ref().expect("countdown set");
        assert_eq!(rs.attempt, 1);
        assert_eq!(rs.max_attempts, 3);
        assert!(rs.esc_aborts);
        assert!(s.model.messages.is_empty(), "auto_retry_start 不报错");

        // 失败：清除 + 错误提示（TS 文案）。
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::RetryEnd {
                success: false,
                attempt: 3,
                final_error: Some("boom".into()),
            }),
        );
        assert!(s.model.retry_status.is_none());
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "Retry failed after 3 attempts: boom"));

        // 成功：清除，无错误提示。
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::RetryCountdown {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 2000,
                error_message: None,
                esc_aborts: true,
            }),
        );
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::RetryEnd {
                success: true,
                attempt: 1,
                final_error: None,
            }),
        );
        assert!(s.model.retry_status.is_none());
    }

    /// 压缩重试倒计时：附带的错误先入转录（TS
    /// summarization_retry_scheduled → showError），Esc 不中止重试。
    #[test]
    fn summarization_retry_scheduled_shows_error_and_countdown() {
        let mut s = state();
        update(
            &mut s,
            Action::Agent(pi_tui::Msg::RetryCountdown {
                attempt: 2,
                max_attempts: 3,
                delay_ms: 4000,
                error_message: Some("Compaction failed: 503".into()),
                esc_aborts: false,
            }),
        );
        assert!(s.model.retry_status.is_some());
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text == "Compaction failed: 503"));
        // Esc：esc_aborts=false → 走压缩链（is_compacting 时 abortCompaction）。
        s.model.is_compacting = true;
        let effects = handle_key(&mut s, key(crossterm::event::KeyCode::Esc, KM::NONE));
        assert_eq!(effects, vec![Effect::AbortCompaction]);
    }

    /// 摘要重试 attempt_start / finished 清除倒计时（回落压缩指示器）。
    #[test]
    fn summarization_retry_attempt_start_clears_countdown() {
        let mut s = state();
        s.model.is_compacting = true;
        s.model.retry_status = Some(pi_tui::app::RetryStatus {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 2000,
            started_at: Instant::now(),
            esc_aborts: false,
        });
        update(&mut s, Action::Agent(pi_tui::Msg::RetryAttemptStart));
        assert!(s.model.retry_status.is_none(), "倒计时清除，回落压缩标签");
        assert!(s.model.is_compacting);
    }

    // ============================================================
    // Theme setting resolution (TS parseAutoThemeSetting / resolveThemeSetting)
    // ============================================================

    #[test]
    fn auto_theme_setting_requires_exactly_one_slash() {
        assert_eq!(
            parse_auto_theme_setting("light/dark"),
            Some(("light", "dark"))
        );
        // Spaces around names are trimmed.
        assert_eq!(
            parse_auto_theme_setting(" light / dark "),
            Some(("light", "dark"))
        );
        // Empty side, two slashes, no slash → not an auto setting.
        assert_eq!(parse_auto_theme_setting("light/"), None);
        assert_eq!(parse_auto_theme_setting("/dark"), None);
        assert_eq!(parse_auto_theme_setting("a/b/c"), None);
        assert_eq!(parse_auto_theme_setting("dark"), None);
    }

    #[test]
    fn resolve_theme_setting_auto_follows_terminal_theme() {
        use pi_tui::detect::TerminalTheme;
        let auto = Some("solarized-light/solarized-dark");
        assert_eq!(
            resolve_theme_setting(auto, TerminalTheme::Light).as_deref(),
            Some("solarized-light")
        );
        assert_eq!(
            resolve_theme_setting(auto, TerminalTheme::Dark).as_deref(),
            Some("solarized-dark")
        );
        // Explicit name is used verbatim, independent of the terminal theme.
        assert_eq!(
            resolve_theme_setting(Some("light"), TerminalTheme::Dark).as_deref(),
            Some("light")
        );
        // "dark/light.json" is a *valid* auto pair in TS (lightTheme=dark,
        // darkTheme=light.json) — resolved through the terminal theme.
        assert_eq!(
            resolve_theme_setting(Some("dark/light.json"), TerminalTheme::Dark).as_deref(),
            Some("light.json")
        );
        // Slash values that fail parseAutoThemeSetting (two slashes) mean
        // "no theme" (TS resolveThemeSetting returns undefined).
        assert_eq!(
            resolve_theme_setting(Some("a/b/c"), TerminalTheme::Dark),
            None
        );
        // No setting → no resolution.
        assert_eq!(resolve_theme_setting(None, TerminalTheme::Dark), None);
    }

    // ── /login /logout（A1 API-key 认证）────────────────────────────────

    /// `/login` offers every known built-in provider, not only those whose
    /// bundled model catalog is currently populated (`opencode-go` ships no
    /// models — TS lists registered providers regardless of catalog state).
    #[test]
    fn login_providers_include_builtins_without_models() {
        let registry = crate::core::model_registry::ModelRegistry::new(Vec::new());
        let providers = login_providers_for(&registry);
        assert!(
            providers
                .iter()
                .any(|(id, name)| id == "opencode-go" && name == "OpenCode Go"),
            "opencode-go must be login-able: {providers:?}"
        );
        assert!(providers.iter().any(|(id, _)| id == "anthropic"));
        // Sorted by id (BTreeMap order) so the list is stable.
        let mut sorted = providers.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(providers, sorted);
    }

    /// `/login` provider argument completion fuzzy-filters by id/display name.
    #[tokio::test]
    async fn provider_argument_completions_fuzzy_filter() {
        let providers = vec![
            ("anthropic".to_string(), "Anthropic".to_string()),
            ("openai".to_string(), "OpenAI".to_string()),
        ];
        let f = provider_argument_completions(providers);
        let items = f("anth".to_string()).await.expect("provider 补全");
        assert_eq!(items.len(), 1, "anth 只匹配 anthropic: {items:?}");
        assert_eq!(items[0].value, "anthropic");
        assert_eq!(items[0].label, "Anthropic");
    }

    fn login_state() -> AppState {
        let mut s = state();
        s.login_providers = vec![
            ("anthropic".into(), "Anthropic".into()),
            ("openai".into(), "OpenAI".into()),
        ];
        s
    }

    /// `/login` without a provider lists usage instead of being sent as a
    /// chat message (regression: it used to fall through to `submit_message`).
    #[test]
    fn slash_login_without_provider_shows_usage() {
        let mut s = login_state();
        let effects = slash_command(&mut s, "/login");
        assert!(effects.is_empty());
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text.contains("Usage: /login <provider>")));
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
    }

    /// `/login <provider>` opens the masked secret input for the provider
    /// (matched case-insensitively by id or display name).
    #[test]
    fn slash_login_with_provider_opens_secret_input() {
        let mut s = login_state();
        let effects = slash_command(&mut s, "/login anthropic");
        assert!(effects.is_empty());
        assert!(
            matches!(&s.model.mode, pi_tui::AppMode::Secret { title, message, value }
            if title == "Login to Anthropic"
                && message == "Enter Anthropic API key"
                && value.is_empty())
        );
        assert!(matches!(s.pending_ui, Some(PendingUi::LoginApiKey { .. })));
    }

    /// A display name (not just the id) selects the provider.
    #[test]
    fn slash_login_accepts_display_name() {
        let mut s = login_state();
        slash_command(&mut s, "/login OpenAI");
        assert!(
            matches!(&s.pending_ui, Some(PendingUi::LoginApiKey { provider }) if provider == "openai")
        );
    }

    /// Unknown provider → error listing available providers, no prompt.
    #[test]
    fn slash_login_unknown_provider_errors() {
        let mut s = login_state();
        let effects = slash_command(&mut s, "/login nope");
        assert!(effects.is_empty());
        assert!(s
            .model
            .messages
            .iter()
            .any(|m| m.role == "system" && m.text.contains("Unknown provider")));
        assert!(s.pending_ui.is_none());
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
    }

    /// Submitting the secret emits the login command with the entered key and
    /// closes the prompt without putting the secret in the transcript.
    #[test]
    fn secret_input_enter_emits_login_command() {
        let mut s = login_state();
        slash_command(&mut s, "/login anthropic");
        for c in "sk-secret".chars() {
            let key = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(c),
                crossterm::event::KeyModifiers::NONE,
            );
            assert!(handle_secret_key(&mut s, key).is_empty());
        }
        let effects = handle_secret_key(
            &mut s,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::LoginApiKey {
                provider: "anthropic".into(),
                key: "sk-secret".into(),
            })]
        );
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
        assert!(s.pending_ui.is_none());
        // The secret never lands in the transcript.
        assert!(!s
            .model
            .messages
            .iter()
            .any(|m| m.text.contains("sk-secret")));
    }

    /// Esc cancels the login without emitting an effect.
    #[test]
    fn secret_input_esc_cancels() {
        let mut s = login_state();
        slash_command(&mut s, "/login openai");
        let effects = handle_secret_key(
            &mut s,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        assert!(effects.is_empty());
        assert!(matches!(s.model.mode, pi_tui::AppMode::Chat));
        assert!(s.pending_ui.is_none());
    }

    /// `/logout <provider>` routes to the agent task, never a chat message.
    #[test]
    fn slash_logout_routes_to_agent_command() {
        let mut s = login_state();
        let effects = slash_command(&mut s, "/logout anthropic");
        assert_eq!(
            effects,
            vec![Effect::AgentCommand(AgentCmd::LogoutProvider {
                provider: "anthropic".into(),
            })]
        );
    }
}
