//! 子 agent 执行器注入点。
//!
//! 编排逻辑（single/parallel/chain、details、进度、输出截断）留在
//! [`super::SubagentExtension`]；具体怎么跑一个子 agent 由 [`SubagentRunner`]
//! 决定。默认的 [`ProcessSubagentRunner`] 沿用 `pi --mode json` 子进程路径；
//! 宿主（例如 GUI）可以注入进程内 SDK 执行器。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pi_extension_api::wait_aborted;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

/// 子进程 stderr 的保留上限（继续读完但只留这么多，防止内存被日志吃满）。
const MAX_STDERR_BYTES: usize = 256 * 1024;

/// 一次子 agent 运行的输入。
#[derive(Clone, Debug)]
pub struct SubagentRunSpec {
    /// agent 定义名（`find_agent` 解析出来的 `name`）。
    pub agent: String,
    /// 任务文本（不含 `Task: ` 前缀）。
    pub task: String,
    /// 实际运行目录（已解析 `cwd` 覆盖）。
    pub cwd: String,
    /// 实际使用的模型字符串；`None` 表示用宿主默认模型。
    pub model: Option<String>,
    /// 仅当 agent 未显式指定 model 时传入的父会话 thinking level。
    pub thinking_level: Option<String>,
    /// agent frontmatter 的工具白名单（空列表归一为 `None`）。
    pub tools: Option<Vec<String>>,
    /// agent 正文，追加到 system prompt。
    pub system_prompt: String,
}

/// 运行期上下文：中止信号与逐条消息回调。
#[derive(Clone)]
pub struct SubagentRunContext {
    /// 父级中止信号（`ToolInvocation::abort`）。
    pub abort: Option<tokio::sync::watch::Receiver<bool>>,
    /// 每产出一条 `message_end` 消息时调用（驱动进度上报）。
    pub on_message: Arc<dyn Fn(Value) + Send + Sync>,
}

impl SubagentRunContext {
    /// 组装运行上下文。
    #[must_use]
    pub fn new(
        abort: Option<tokio::sync::watch::Receiver<bool>>,
        on_message: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> Self {
        Self { abort, on_message }
    }
}

/// 一次子 agent 运行的结果。
///
/// `messages` 使用 `message_end` 的 wire shape（`role` / `content` / `usage` /
/// `stopReason` / `errorMessage` 等），供 `SubagentExtension` 统一聚合 usage 与
/// 构造 `details`。
#[derive(Clone, Debug, Default)]
pub struct SubagentRunOutput {
    /// 最终消息列表（权威结果，用于构造 `details.results[].messages`）。
    pub messages: Vec<Value>,
    /// 失败诊断（子进程 stderr 或执行器错误）。
    pub stderr: String,
    /// 退出码（非 0 视为失败）。
    pub exit_code: i32,
    /// 停止原因（`stop` / `error` / `aborted` 等）。
    pub stop_reason: Option<String>,
    /// 错误信息（优先于 stderr 的失败文案）。
    pub error_message: Option<String>,
}

/// `SubagentRunner::run` 返回的 future。
pub type SubagentRunFuture = Pin<Box<dyn Future<Output = SubagentRunOutput> + Send + 'static>>;

/// 子 agent 执行器注入点。
pub trait SubagentRunner: Send + Sync {
    /// 运行一个子 agent。
    fn run(&self, spec: SubagentRunSpec, context: SubagentRunContext) -> SubagentRunFuture;
}

/// 共享 owner 的 runner 句柄。
pub type BoxedSubagentRunner = Arc<dyn SubagentRunner>;

/// 默认进程执行器：`{pi_binary} --mode json -p --no-session ...`。
#[derive(Clone, Debug)]
pub struct ProcessSubagentRunner {
    pi_binary: String,
}

impl ProcessSubagentRunner {
    /// 指定 pi 可执行文件。
    #[must_use]
    pub fn new(pi_binary: impl Into<String>) -> Self {
        Self {
            pi_binary: pi_binary.into(),
        }
    }

    /// 使用当前可执行文件（pi-rs CLI 单二进制自调用）。
    #[must_use]
    pub fn current_exe() -> Self {
        Self::new(pi_invocation())
    }
}

impl SubagentRunner for ProcessSubagentRunner {
    fn run(&self, spec: SubagentRunSpec, context: SubagentRunContext) -> SubagentRunFuture {
        let pi_binary = self.pi_binary.clone();
        Box::pin(run_process_subagent(pi_binary, spec, context))
    }
}

/// 子 agent 可执行文件：默认复用当前能执行 pi 的入口
/// （TS `getPiInvocation` 的 Rust 版本——pi-rs 是单二进制，直接用自身路径）。
fn pi_invocation() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "pi".to_string())
}

async fn run_process_subagent(
    pi_binary: String,
    spec: SubagentRunSpec,
    context: SubagentRunContext,
) -> SubagentRunOutput {
    let SubagentRunContext { abort, on_message } = context;
    let mut output = SubagentRunOutput::default();

    if !std::path::Path::new(&spec.cwd).is_dir() {
        output.exit_code = 1;
        output.stderr = format!(
            "Invalid cwd (not a directory): {} (binary: {pi_binary})",
            spec.cwd
        );
        return output;
    }

    let mut args: Vec<String> = vec![
        "--mode".to_string(),
        "json".to_string(),
        "-p".to_string(),
        "--no-session".to_string(),
    ];
    if let Some(model) = &spec.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    if let Some(level) = &spec.thinking_level {
        args.push("--thinking".to_string());
        args.push(level.clone());
    }
    if let Some(tools) = spec.tools.as_ref().filter(|t| !t.is_empty()) {
        args.push("--tools".to_string());
        args.push(tools.join(","));
    }
    // 原版把 agent 正文写临时文件后走 `--append-system-prompt <path>`；
    // pi-rs 的 `--append-prompt` 收字面文本，直接传正文（同样的语义）。
    if !spec.system_prompt.trim().is_empty() {
        args.push("--append-prompt".to_string());
        args.push(spec.system_prompt.clone());
    }
    args.push(format!("Task: {}", spec.task));

    let mut command = Command::new(&pi_binary);
    command.args(&args);
    command.current_dir(&spec.cwd);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    // 没有 abort signal 可用（扩展 API 未暴露），task 被 drop 时杀掉子进程
    // 是唯一的兜底，防孤儿进程。
    command.kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            output.exit_code = 1;
            output.stderr = format!(
                "Failed to spawn pi: {e} (binary: {pi_binary}, cwd: {})",
                spec.cwd
            );
            return output;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // stderr 必须持续读走，否则子进程写满管道会阻塞；保留量设上限，避免
    // 一个刷日志的子进程把内存吃满（原版是无上限字符串拼接）。
    //
    // 结果写进共享缓冲而不是让任务返回：子进程退出后孙进程可能仍持有
    // 管道写端（例如子 agent 起过的 bash 留下的后台进程），等 EOF 会把
    // 工具调用挂住——原版只在子进程 `close` 事件上 resolve，不等流结束。
    let stderr_buf: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));
    let stderr_sink = Arc::clone(&stderr_buf);
    // 读到 EOF 时通知主任务（`Ok(0)`），这样正常结束就立刻返回 stderr，
    // 只有孙进程还攥着写端的病态情况才靠超时兜底。
    let (stderr_eof_tx, stderr_eof_rx) = tokio::sync::oneshot::channel::<()>();
    let stderr_task = tokio::spawn(async move {
        let mut collected: Vec<u8> = Vec::new();
        if let Some(mut stderr) = stderr {
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => {
                        let _ = stderr_eof_tx.send(());
                        break;
                    }
                    Ok(n) => {
                        let room = MAX_STDERR_BYTES.saturating_sub(collected.len());
                        collected.extend_from_slice(&chunk[..room.min(n)]);
                        *stderr_sink
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            String::from_utf8_lossy(&collected).into_owned();
                    }
                }
            }
        }
        if collected.len() >= MAX_STDERR_BYTES {
            stderr_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_str("\n[stderr truncated]");
        }
    });

    let mut abort_rx = abort;
    let mut aborted = false;
    if let Some(stdout) = stdout {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let line = tokio::select! {
                biased;
                () = wait_aborted(&mut abort_rx) => {
                    aborted = true;
                    break;
                }
                next = lines.next_line() => match next {
                    Ok(Some(line)) => line,
                    // EOF / 读错误都结束循环（failed 判定看 exit code）
                    Ok(None) | Err(_) => break,
                },
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if event.get("type").and_then(Value::as_str) == Some("message_end") {
                if let Some(message) = event.get("message") {
                    let message = message.clone();
                    output.messages.push(message.clone());
                    on_message(message);
                }
            }
        }
    }

    // stdout 可能先于进程退出到达 EOF。等待退出时仍要监听 abort，
    // 否则子进程关闭 stdout 后会留下无法中止的等待窗口。
    let status = if aborted || abort_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        // 原版：`proc.kill("SIGTERM")`，5s 后 `SIGKILL`，然后抛
        // "Subagent was aborted"。这里直接 SIGKILL（子进程没有需要优雅
        // 收尾的状态），结果标记 aborted 让上层按失败处理。
        aborted = true;
        let _ = child.start_kill();
        tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        tokio::select! {
            biased;
            () = wait_aborted(&mut abort_rx) => {
                aborted = true;
                let _ = child.start_kill();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    child.wait(),
                )
                .await;
                None
            }
            status = child.wait() => status.ok(),
        }
    };
    // TS: `proc.on("close", code => resolve(code ?? 0))` —— 被信号杀死
    // （code 为 null）时按 0 处理，失败判定交给 stopReason。
    output.exit_code = status.and_then(|status| status.code()).unwrap_or(0);
    // 子进程已退出：等 stderr 读到 EOF（正常情况立刻返回），最多 2s，
    // 之后放弃——孙进程可能仍持有写端（原版只在 `close` 事件上 resolve，
    // 也不等流结束）。
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stderr_eof_rx).await;
    stderr_task.abort();
    output.stderr = stderr_buf
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if aborted {
        output.stop_reason = Some("aborted".to_string());
        output.error_message = Some("Subagent was aborted".to_string());
    }
    output
}
