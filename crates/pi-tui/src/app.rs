//! Elm architecture core — Model, Msg, update, view, Cmd.
//!
//! The view follows the TS original interactive TUI
//! (`packages/coding-agent/src/modes/interactive`): the transcript renders
//! user messages as full-width background boxes, tool calls as
//! state-colored boxes (pending/success/error, output previewed to 10
//! lines when not expanded), assistant text plain; the dock is a status
//! line (spinner), a bordered editor and a two-line footer with the
//! context usage left and the model right-aligned. Colors come from the
//! TS built-in dark theme (see [`crate::theme`]).

use std::collections::HashMap;
use std::sync::Arc;

use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget};
use ratatui::Frame;

use crate::components::{
    Completer, CompletionCommand, CompletionInput, CompletionItem, CompletionRequest,
    CompletionTrigger, Editor, Input, Markdown, SelectList,
};
use crate::render::wrap::word_wrap_line_with_joiners;
use crate::selection::{
    columns_for_row, line_range, word_range, ClickTarget, Granularity, SelPoint, SelSpace,
    Selection,
};
use crate::theme::Theme;

// ============================================================================
// Edit tool diff rendering (TS `components/diff.ts` `renderDiff`)
// ============================================================================

/// TS `parseDiffLine`: `^([+\-\s])(\s*\d*)\s(.*)$` — leading prefix
/// (`+`/`-`/space), an optional line-number run (kept verbatim, including
/// padStart spaces), then a mandatory whitespace separator, then content.
fn parse_diff_line(line: &str) -> Option<(char, String, &str)> {
    let mut chars = line.chars();
    let prefix = chars.next()?;
    if !matches!(prefix, '+' | '-' | ' ' | '\t') {
        return None;
    }
    let rest = chars.as_str();
    let bytes = rest.as_bytes();
    // (\s*\d*): optional whitespace run, then digits.
    let mut idx = 0;
    while idx < bytes.len() && (bytes[idx] == b' ' || bytes[idx] == b'\t') {
        idx += 1;
    }
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    // Mandatory separator whitespace before content. When the greedy
    // `\s*\d*` run consumed everything, the regex engine backtracks:
    // `\s*` gives up its whitespace so `\s` can match it (`- abc` →
    // lineNum "", content "abc").
    let separator = idx < bytes.len() && (bytes[idx] == b' ' || bytes[idx] == b'\t');
    if separator {
        let line_num = rest[..idx].to_string();
        let content = &rest[idx + 1..];
        Some((prefix, line_num, content))
    } else if idx > 0 && bytes[0] == b' ' {
        // Backtrack: `\s*` takes nothing, `\s` takes the first space.
        Some((prefix, String::new(), &rest[idx..]))
    } else {
        None
    }
}

/// TS `replaceTabs`: tabs render as three spaces.
fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// TS `renderIntraLineDiff` (word-level diff of a single removed/added line
/// pair): changed tokens render with inverse video; leading whitespace of the
/// first changed token is kept plain so indentation is not highlighted.
fn intra_line_spans(
    old: &str,
    new: &str,
    removed_style: Style,
    added_style: Style,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    use similar::{ChangeTag, TextDiff};

    let diff = TextDiff::from_words(old, new);
    let mut removed_line: Vec<Span<'static>> = Vec::new();
    let mut added_line: Vec<Span<'static>> = Vec::new();
    let mut first_removed = true;
    let mut first_added = true;

    for change in diff.iter_all_changes() {
        let value = change.value();
        match change.tag() {
            ChangeTag::Delete => {
                let mut v = value.to_string();
                if first_removed {
                    let leading_len = v.len() - v.trim_start().len();
                    if leading_len > 0 {
                        removed_line.push(Span::raw(v[..leading_len].to_string()));
                        v = v[leading_len..].to_string();
                    }
                    first_removed = false;
                }
                if !v.is_empty() {
                    removed_line.push(Span::styled(
                        v,
                        removed_style.add_modifier(Modifier::REVERSED),
                    ));
                }
            }
            ChangeTag::Insert => {
                let mut v = value.to_string();
                if first_added {
                    let leading_len = v.len() - v.trim_start().len();
                    if leading_len > 0 {
                        added_line.push(Span::raw(v[..leading_len].to_string()));
                        v = v[leading_len..].to_string();
                    }
                    first_added = false;
                }
                if !v.is_empty() {
                    added_line.push(Span::styled(
                        v,
                        added_style.add_modifier(Modifier::REVERSED),
                    ));
                }
            }
            ChangeTag::Equal => {
                removed_line.push(Span::raw(value.to_string()));
                added_line.push(Span::raw(value.to_string()));
            }
        }
    }
    (removed_line, added_line)
}

/// One diff line rendered inside the edit tool box: context lines in
/// `toolDiffContext`, `-` lines in `toolDiffRemoved`, `+` lines in
/// `toolDiffAdded`; a single removed/added pair gets intra-line word
/// highlighting (TS `renderDiff`). Returns the line height consumed.
/// TS `renderDiff` 主循环的一步：渲染 `lines[i]`。`-` 行会前瞻收集连续
/// 的 `-`/`+` 行做分组——恰好 1 删 1 增时做词级 intra-line 高亮（inverse
/// 标记变更 token），否则整组按行着色。返回消费的行数。
fn render_edit_diff_line(
    frame: &mut Buffer,
    area: Rect,
    y: i32,
    bg: Color,
    lines: &[&str],
    i: usize,
    t: &Theme,
) -> usize {
    let removed_style = Style::new().fg(t.diff_removed);
    let added_style = Style::new().fg(t.diff_added);
    let context_style = Style::new().fg(t.diff_context);

    let Some((prefix, line_num, content)) = parse_diff_line(lines[i]) else {
        // Non-diff line (blank, "..." skips, unparseable): context color, verbatim.
        render_boxed_row(
            frame,
            area,
            y,
            bg,
            vec![Span::styled(lines[i].to_string(), context_style)],
        );
        return 1;
    };

    match prefix {
        '-' => {
            // Collect consecutive removed lines, then consecutive added lines
            // (TS groups a change block the same way).
            let mut removed: Vec<(String, String)> = Vec::new();
            let mut j = i;
            while j < lines.len() {
                let Some((p, ln, c)) = parse_diff_line(lines[j]) else {
                    break;
                };
                if p != '-' {
                    break;
                }
                removed.push((ln, c.to_string()));
                j += 1;
            }
            let mut added: Vec<(String, String)> = Vec::new();
            while j < lines.len() {
                let Some((p, ln, c)) = parse_diff_line(lines[j]) else {
                    break;
                };
                if p != '+' {
                    break;
                }
                added.push((ln, c.to_string()));
                j += 1;
            }
            let consumed = removed.len() + added.len();

            if removed.len() == 1 && added.len() == 1 {
                // Single-line modification: word-level diff with inverse
                // video on the changed tokens (TS `renderIntraLineDiff`).
                let (removed_spans, added_spans) = intra_line_spans(
                    &replace_tabs(&removed[0].1),
                    &replace_tabs(&added[0].1),
                    removed_style,
                    added_style,
                );
                let mut r = vec![Span::styled(format!("-{} ", removed[0].0), removed_style)];
                r.extend(removed_spans);
                render_boxed_row(frame, area, y, bg, r);
                let mut a = vec![Span::styled(format!("+{} ", added[0].0), added_style)];
                a.extend(added_spans);
                render_boxed_row(frame, area, y + 1, bg, a);
            } else {
                let mut ly = y;
                for (ln, content) in &removed {
                    render_boxed_row(
                        frame,
                        area,
                        ly,
                        bg,
                        vec![Span::styled(
                            format!("-{ln} {}", replace_tabs(content)),
                            removed_style,
                        )],
                    );
                    ly += 1;
                }
                for (ln, content) in &added {
                    render_boxed_row(
                        frame,
                        area,
                        ly,
                        bg,
                        vec![Span::styled(
                            format!("+{ln} {}", replace_tabs(content)),
                            added_style,
                        )],
                    );
                    ly += 1;
                }
            }
            consumed
        }
        '+' => {
            render_boxed_row(
                frame,
                area,
                y,
                bg,
                vec![Span::styled(
                    format!("+{line_num} {}", replace_tabs(content)),
                    added_style,
                )],
            );
            1
        }
        _ => {
            render_boxed_row(
                frame,
                area,
                y,
                bg,
                vec![Span::styled(
                    format!(" {line_num} {}", replace_tabs(content)),
                    context_style,
                )],
            );
            1
        }
    }
}

const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Tool-output preview lines when not expanded (TS
/// `FALLBACK_PREVIEW_LINES` = 10: the fallback tool renderer shows the
/// first 10 lines plus `... (N more lines, ctrl+o to expand)`).
const FALLBACK_PREVIEW_LINES: usize = 10;
/// Tool-output tail preview for the bash renderer (TS
/// `BASH_PREVIEW_LINES` = 5 in `core/tools/bash.ts`).
const BASH_PREVIEW_LINES: usize = 5;
/// Read renderer preview lines when not expanded (TS
/// `formatReadResult`: literal `10`, full result when expanded).
const READ_PREVIEW_LINES: usize = 10;
/// Horizontal padding inside user/tool boxes (TS `outputPad` = 1).
const BOX_PAD_X: u16 = 1;
/// Vertical padding inside user/tool boxes (TS `Box(padX, 1, bg)`).
const BOX_PAD_Y: u16 = 1;
/// Minimum content rows of the input editor (TS `max(5, 30% rows)`).
const EDITOR_MIN_ROWS: u16 = 5;

/// Body render helpers write into an off-screen *content* buffer (for the
/// transcript) as well as the live frame, so they take `&mut Buffer`.
/// This shim keeps the original `frame.render_widget(...)` call shape.
trait RenderWidgetExt {
    fn render_widget<W: Widget>(&mut self, widget: W, area: Rect);
}

impl RenderWidgetExt for Buffer {
    fn render_widget<W: Widget>(&mut self, widget: W, area: Rect) {
        widget.render(area, self);
    }
}
/// Context usage thresholds (TS footer: error >90, warning >70).
const CTX_ERROR_PCT: u8 = 90;
const CTX_WARNING_PCT: u8 = 70;

// ============================================================================
// Cmd
// ============================================================================

#[derive(Debug)]
pub enum Cmd {
    Quit,
    /// 请求宿主异步计算补全候选（slash 命令 fuzzy / 命令参数 / `@` 文件走查）。
    RequestCompletion(CompletionRequest),
    /// Ctrl+X（TS `app.message.copy`）：复制最后一条 assistant 消息到系统
    /// 剪贴板——由宿主（interactive 模式）在 agent 任务里执行。
    CopyLastMessage,
    /// 复制当前 app-owned 选区（copy-on-select 松手 / Ctrl+X preferSelection）。
    /// 宿主写系统剪贴板并回显三态结果。
    CopySelection(String),
    /// Ctrl+C 单次按下且 run 进行中：清空编辑器后由宿主中止当前 run。
    AbortRun,
    /// Esc 在流式/工具运行中按下（参数为按下时编辑器文本）：由宿主清空
    /// 排队消息并中止 run，再把排队文本还原回编辑器。
    AbortRunAndClearQueues(String),
    /// Esc 在压缩进行中按下：由宿主无锁中止压缩。
    AbortCompaction,
    /// Esc 在自动重试退避中按下：由宿主中止退避。
    AbortRetry,
    /// Esc 在 bash 工具运行中按下：由宿主中止 bash。
    AbortBash,
}

/// Cumulative token/cost totals for the footer stats line (TS
/// `createUsageTotals()` + `addUsageToTotals()`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
    /// Cache hit rate of the latest assistant message (TS
    /// `latestCacheHitRate` — shown as `CH{n}%` when any cache tokens were
    /// used).
    pub cache_hit_rate: Option<f64>,
}

/// Format token counts for the compact footer display (TS
/// `formatTokens()`): `<1000` raw, `<10k` one decimal + `k`, `<1M` rounded
/// `k`, `<10M` one decimal + `M`, else rounded `M`.
pub fn format_tokens(count: u64) -> String {
    if count < 1000 {
        return count.to_string();
    }
    if count < 10_000 {
        return format!("{:.1}k", round_one_decimal(count as f64 / 1000.0));
    }
    if count < 1_000_000 {
        return format!("{}k", (count as f64 / 1000.0).round() as u64);
    }
    if count < 10_000_000 {
        return format!("{:.1}M", round_one_decimal(count as f64 / 1_000_000.0));
    }
    format!("{}M", (count as f64 / 1_000_000.0).round() as u64)
}

/// Round to one decimal with JS `toFixed` semantics (half away from zero),
/// not Rust's default round-half-to-even (see PORTING_MISTAKES #8).
fn round_one_decimal(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

// ============================================================================
// State types
// ============================================================================

#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Stable block id (transcript ordering / identity).
    pub id: u64,
    /// Agent-side tool call id — the row's identity for state/output
    /// updates. Two calls of the same tool never share a row.
    pub call_id: String,
    pub name: String,
    pub state: ToolCallState,
    /// JSON-serialized tool arguments (TS `JSON.stringify(args, null, 2)`
    /// — rendered below the title like the TS fallback tool component).
    pub args: String,
    pub output: String,
    /// Output truncation metadata (TS `details.truncation` + full output
    /// path) — renders the warning line for bash/read.
    pub truncation: Option<ToolTruncation>,
    /// Wall-clock start of the execution (TS bash renderer records
    /// `startedAt` in `renderCall`; drives the `Elapsed`/`Took` line).
    pub started_at: Option<std::time::Instant>,
    /// Wall-clock end (TS bash renderer sets `endedAt` when the result is
    /// no longer partial).
    pub ended_at: Option<std::time::Instant>,
    /// 工具结果的 `details`（结构化，如 subagent 的 `mode`/`results`）。
    /// 自定义渲染（[`CustomToolRenderFn`]）拿它来画折叠/展开视图。
    pub details: Option<serde_json::Value>,
    /// Internal revision bumped by every model-side mutation of this row;
    /// invalidates the cached tool layout (height / wrapped bash preview).
    revision: u64,
}

/// 扩展工具自定义渲染的输入（对齐 TS
/// `renderCall(args, theme, ctx)` / `renderResult(result, {expanded}, theme, ctx)`）。
///
/// pi-tui 不依赖 `pi-extension-api`：宿主（`pi-coding-agent`）把扩展的
/// `ToolRenderFn` 适配成这个回调，用 [`Model::set_custom_tool_render`] 注册。
pub struct CustomToolRenderInput<'a> {
    pub name: &'a str,
    /// 会话 cwd（TS `ctx.cwd`）。
    pub cwd: &'a str,
    /// 是否展开视图（Ctrl+O，TS `{ expanded }`）。
    pub expanded: bool,
    /// 工具参数（TS `args`，JSON 文本）。
    pub args: &'a str,
    /// 工具结果文本（TS `result.content` 的文本部分）。
    pub output: &'a str,
    /// 工具结果 `details`（TS `result.details`）。
    pub details: Option<&'a serde_json::Value>,
    pub is_error: bool,
}

/// 自定义渲染回调。返回 `None` = 该工具不用自定义渲染（走 fallback）。
pub type CustomToolRenderFn =
    Arc<dyn Fn(&CustomToolRenderInput<'_>) -> Option<ToolCustomRender> + Send + Sync>;

/// 文本的语义样式（与 `pi_extension_api::ToolTextStyle` 一一对应）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CustomTextStyle {
    #[default]
    Default,
    Muted,
    Dim,
    Accent,
    Warning,
    Error,
    Success,
    Bold,
}

/// 一段带语义样式的文本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomSpan {
    pub style: CustomTextStyle,
    pub text: String,
}

/// 自定义渲染的内容块（与 `pi_extension_api::ToolRenderBlock` 一一对应）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomBlock {
    /// 一行文本（可分段着色）。
    Line(Vec<CustomSpan>),
    /// 空行（TS `Spacer(1)`）。
    Spacer,
    /// Markdown 块（TS `Markdown` 组件）。
    Markdown(String),
}

/// 自定义渲染输出：标题行 + 有序内容块（对齐 TS 的组件序列）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCustomRender {
    pub title: Vec<CustomSpan>,
    pub blocks: Vec<CustomBlock>,
}

/// 已按当前宽度解析成终端行的自定义工具视图（每帧重建）。
#[derive(Clone, Debug)]
struct CustomToolLines {
    title: Vec<Line<'static>>,
    /// 有序内容块；`Line` 已换行展开、`Spacer` 是空行、`Markdown` 已渲染。
    blocks: Vec<CustomRenderedBlock>,
}

#[derive(Clone, Debug)]
enum CustomRenderedBlock {
    Lines(Vec<Line<'static>>),
    Spacer,
}

#[derive(Debug, Clone)]
pub enum ToolCallState {
    Pending,
    Running,
    Done,
    Failed,
}

/// One item of restored session history, used by
/// [`Model::hydrate_transcript`] (TS `renderSessionItems`). The interactive
/// host converts persisted session entries into these so a resumed session
/// renders its existing conversation instead of an empty chat.
#[derive(Debug, Clone)]
pub enum TranscriptItem {
    /// A message block (`role` is `"user"` / `"assistant"` / `"system"`).
    Message {
        role: String,
        text: String,
        thinking: String,
        stop_reason: Option<StopReason>,
        error_message: Option<String>,
    },
    /// A tool call row (TS `ToolExecutionComponent` construction).
    ToolStart {
        call_id: String,
        name: String,
        args: String,
    },
    /// The result for a tool row added by a previous
    /// [`TranscriptItem::ToolStart`] (TS `component.updateResult`).
    ToolResult {
        call_id: String,
        is_error: bool,
        output: String,
        truncation: Option<ToolTruncation>,
        /// 结果 `details`（自定义渲染用；TS `result.details`）。
        details: Option<serde_json::Value>,
    },
}

/// TS `DEFAULT_MAX_BYTES` / `DEFAULT_MAX_LINES` (tools/truncate.ts) —
/// fallbacks for the truncation warning text when a tool's details omit
/// `maxBytes` / `maxLines` (TS `?? DEFAULT_MAX_BYTES` / `?? DEFAULT_MAX_LINES`).
const DEFAULT_MAX_BYTES: u64 = 50 * 1024;
const DEFAULT_MAX_LINES: u64 = 2000;

/// Bash/read/grep truncation metadata (TS `TruncationResult` + the tool
/// `details` fields) — renders the warning lines inside the tool box.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolTruncation {
    pub truncated: bool,
    pub truncated_by: Option<String>,
    pub output_lines: u64,
    pub total_lines: u64,
    pub max_lines: u64,
    pub max_bytes: u64,
    pub full_output_path: Option<String>,
    /// read: first line exceeded the byte limit (TS `firstLineExceedsLimit`).
    pub first_line_exceeds_limit: bool,
    /// grep: match limit reached (TS `details.matchLimitReached`).
    pub match_limit_reached: Option<u64>,
    /// grep: some lines were truncated (TS `details.linesTruncated`).
    pub lines_truncated: Option<bool>,
}

/// Format a byte count like TS `formatSize` (`B` / `KB` / `MB`).
pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        // JS `toFixed(1)` tie-breaks away from zero; pre-round before the
        // `{:.1}` formatter (which would round half to even).
        format!("{:.1}KB", round_one_decimal(bytes as f64 / 1024.0))
    } else {
        format!(
            "{:.1}MB",
            round_one_decimal(bytes as f64 / (1024.0 * 1024.0))
        )
    }
}

/// Strip ANSI escape sequences (TS `stripAnsi` in utils/ansi.ts): CSI
/// (`ESC [ ... final`) and OSC (`ESC ] ... ST` where ST is BEL, `ESC \`,
/// or `0x9C`).
fn strip_ansi(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\u{1b}' || c == '\u{9b}' {
            // OSC: `ESC ]` ... ST (BEL / `ESC \` / `0x9C`).
            if c == '\u{1b}' && i + 1 < chars.len() && chars[i + 1] == ']' {
                i += 2;
                while i < chars.len() {
                    let s = chars[i];
                    if s == '\u{07}' || s == '\u{9c}' {
                        i += 1;
                        break;
                    }
                    if s == '\u{1b}' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            // CSI: optional intro bytes `[\]()#;?`, optional params
            // `\d{1,4}([;:]\d{0,4})*`, then one final byte
            // `[\dA-PR-TZcf-nq-uy=><~]`.
            let mut j = i + 1;
            if c == '\u{1b}' {
                if j < chars.len() && chars[j] == '[' {
                    j += 1;
                } else {
                    out.push(c);
                    i += 1;
                    continue;
                }
            }
            while j < chars.len() && matches!(chars[j], '[' | ']' | '(' | ')' | '#' | ';' | '?') {
                j += 1;
            }
            if j < chars.len() && chars[j].is_ascii_digit() {
                let mut digits = 0usize;
                while j < chars.len() && chars[j].is_ascii_digit() && digits < 4 {
                    j += 1;
                    digits += 1;
                }
                loop {
                    if j < chars.len() && (chars[j] == ';' || chars[j] == ':') {
                        j += 1;
                        digits = 0;
                        while j < chars.len() && chars[j].is_ascii_digit() && digits < 4 {
                            j += 1;
                            digits += 1;
                        }
                    } else {
                        break;
                    }
                }
            }
            if j < chars.len() && is_csi_final(chars[j]) {
                i = j + 1;
            } else {
                // Not a valid CSI sequence — keep the ESC/CSI introducer.
                out.push(c);
                i += 1;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// CSI final byte class from the TS `stripAnsi` regex
/// (`[\dA-PR-TZcf-nq-uy=><~]` — `cf-nq` is `c` plus `f..=n` plus `q`, so
/// the common SGR final byte `m` is included).
fn is_csi_final(c: char) -> bool {
    matches!(
        c,
        '0'..='9'
            | 'A'..='P'
            | 'R'..='T'
            | 'Z'
            | 'c'
            | 'f'..='n'
            | 'q'
            | 'u'..='y'
            | '='
            | '>'
            | '<'
            | '~'
    )
}

/// Drop control characters that would break terminal rendering, keeping
/// `\t` `\n` `\r` (TS `sanitizeBinaryOutput` in utils/shell.ts).
fn sanitize_binary_output(input: &str) -> String {
    input
        .chars()
        .filter(|&c| {
            let code = c as u32;
            if code == 0x09 || code == 0x0A || code == 0x0D {
                return true;
            }
            if code <= 0x1F {
                return false;
            }
            if (0xFFF9..=0xFFFB).contains(&code) {
                return false;
            }
            true
        })
        .collect()
}

/// Sanitize tool output for display (TS `getTextOutput` in
/// tools/render-utils.ts): `sanitizeBinaryOutput(stripAnsi(text))` then
/// drop `\r`.
fn sanitize_output_text(text: &str) -> String {
    sanitize_binary_output(&strip_ansi(text)).replace('\r', "")
}

/// Format a duration like TS `formatDuration` (`core/tools/renderers/bash.ts`):
/// `< 60s` → one decimal plus `s`; otherwise `Nm Ns`, and `Hh Mm Ns` past an
/// hour.
fn format_duration(ms: u128) -> String {
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        // JS `toFixed(1)` rounds half away from zero.
        return format!("{:.1}s", (seconds * 10.0).round() / 10.0);
    }
    let total_seconds = seconds.floor() as u128;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {remainder}s", minutes / 60, minutes % 60)
}

/// One selectable row in a [`PanelState`].
#[derive(Debug, Clone, Default)]
pub struct PanelItem {
    /// Row label.
    pub label: String,
    /// Optional secondary text shown after the label.
    pub description: Option<String>,
}

/// Optional text input at the bottom of a [`PanelState`].
#[derive(Debug, Clone, Default)]
pub struct PanelInput {
    /// Prompt shown before the value.
    pub label: String,
    /// Current value.
    pub value: String,
}

/// A framed, selectable panel rendered in the editor dock.
///
/// Used by extensions and built-in managers (MCP) to show a multi-level menu
/// without changing the transcript. Key handling stays with the owner.
#[derive(Debug, Clone, Default)]
pub struct PanelState {
    /// Panel title.
    pub title: String,
    /// Lines shown below the title.
    pub details: Vec<String>,
    /// Error line shown in the error color.
    pub error: Option<String>,
    /// Selectable rows.
    pub items: Vec<PanelItem>,
    /// Selected row index.
    pub selected: usize,
    /// Text shown when `items` is empty.
    pub empty: Option<String>,
    /// Footer hint.
    pub footer: Option<String>,
    /// Optional input row.
    pub input: Option<PanelInput>,
}

pub enum AppMode {
    Chat,
    Select {
        list: SelectList,
    },
    Editor {
        editor: Box<Editor>,
        title: String,
    },
    Secret {
        title: String,
        message: String,
        value: String,
    },
    Panel {
        panel: PanelState,
    },
}
/// Terminal stop reason of an assistant message (TS `StopReason`), used to
/// render the TS post-content notices (truncated/aborted/error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Length,
    Aborted,
    Error,
}

pub struct Message {
    /// Stable block id (transcript ordering / identity).
    pub id: u64,
    pub role: String,
    pub text: String,
    /// Streaming markdown renderer for this message's content.
    md: Markdown,
    /// Thinking content (TS `thinking` content blocks) — rendered in
    /// `thinkingText` italic below the text, like the TS
    /// `AssistantMessageComponent`.
    pub thinking: String,
    /// Streaming markdown renderer for the thinking content.
    thinking_md: Markdown,
    /// Terminal stop reason — renders the TS post-content notice.
    pub stop_reason: Option<StopReason>,
    /// Provider error message (TS `errorMessage`).
    pub error_message: Option<String>,
}

impl Message {
    /// Create a message and feed its initial text through the markdown
    /// pipeline. `width` is the wrap width at construction; the renderer
    /// re-wraps automatically on subsequent width changes. `theme` colours
    /// both the body and thinking markdown (TS drives them from the one
    /// global `theme`).
    pub fn new(
        id: u64,
        role: impl Into<String>,
        text: impl Into<String>,
        width: usize,
        theme: &Theme,
    ) -> Self {
        let text = text.into();
        let md = Markdown::with_theme(&text, width, theme);
        let thinking_md = Markdown::with_theme("", width, theme);
        Self {
            id,
            role: role.into(),
            text,
            md,
            thinking: String::new(),
            thinking_md,
            stop_reason: None,
            error_message: None,
        }
    }

    /// Append a thinking delta (TS `thinking_delta` events) — routed
    /// through the thinking markdown pipeline.
    pub fn append_thinking(&mut self, delta: &str) {
        self.thinking.push_str(delta);
        self.thinking_md.append_text(delta);
    }
}

pub struct Dialog {
    pub title: String,
    pub message: String,
    pub buttons: Vec<DialogButton>,
    pub selected: usize,
}
pub struct DialogButton {
    pub label: &'static str,
    pub action: DialogAction,
}
pub enum DialogAction {
    Confirm,
    ConfirmAlways,
    Cancel,
    Custom(&'static str),
}

// ============================================================================
// Model
// ============================================================================

/// An extension-contributed inline widget (TS `ui.setWidget(key, lines, {placement})`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetBlock {
    pub key: String,
    pub lines: Vec<String>,
    /// `true` = rendered below the editor, `false` = above it.
    pub below_editor: bool,
}

pub struct Model {
    pub theme: Theme,
    pub width: u16,
    pub height: u16,
    pub mode: AppMode,
    pub messages: Vec<Message>,
    pub is_streaming: bool,
    pub input: Input,
    pub model_name: String,
    pub tick: u64,
    pub active_tools: Vec<ToolCall>,
    pub dialog: Option<Dialog>,
    pub completer: Completer,
    pub scroll_offset: usize,
    pub auto_scroll: bool,
    pub cwd: String,
    pub git_branch: Option<String>,
    /// Context usage percentage (TS `contextUsage.percent`, one decimal).
    pub context_usage_pct: f64,
    /// Whether context usage is known (TS shows `?/window` when null).
    pub context_usage_known: bool,
    pub elapsed_secs: u64,
    /// Next stable block id (messages and tool calls share one sequence).
    next_block_id: u64,
    // ── TS footer data (FooterComponent) ────────────────────────────────
    /// Session display name — appended to the pwd line (`pwd • name`).
    pub session_name: Option<String>,
    /// Cumulative token/cost totals (TS `usageTotals`).
    pub usage_totals: UsageTotals,
    /// Context window of the active model (TS `contextWindow`).
    pub context_window: u64,
    /// Auto-compaction enabled — appends ` (auto)` to the context display.
    pub auto_compact: bool,
    /// Current thinking level (TS `state.thinkingLevel`).
    pub thinking_level: Option<String>,
    /// Provider of the active model (TS `state.model.provider`).
    pub provider: Option<String>,
    /// Whether the active model supports reasoning (TS `model.reasoning`).
    pub reasoning: bool,
    /// Distinct providers with available models — the `(provider)` prefix is
    /// only shown when > 1 (TS `footerData.getAvailableProviderCount()`).
    pub available_provider_count: usize,
    /// Subscription-backed provider (Kimi Coding or OAuth): appends ` (sub)`
    /// to the cost and shows the cost even when it is zero (TS
    /// `usingSubscription`).
    pub using_subscription: bool,
    /// `PI_EXPERIMENTAL=1` — appends the `• xp` badge (TS
    /// `areExperimentalFeaturesEnabled()`).
    pub experimental: bool,
    /// Inline widgets contributed by extensions (TS `ui.setWidget`): one entry
    /// per key, rendered above or below the editor.
    pub widgets: Vec<WidgetBlock>,
    /// Custom spinner text (TS `ui.setWorkingMessage`). `None` = default
    /// "Working...".
    pub working_message: Option<String>,
    /// Whether the spinner line is shown while busy (TS `ui.setWorkingVisible`).
    pub working_visible: bool,
    // ── Startup header (TS builtInHeader ExpandableText) ────────────────
    /// Whether the startup header is visible (TS shows it unless quiet
    /// startup is configured).
    pub show_header: bool,
    /// Ctrl+O (app.tools.expand): expands the header and all tool outputs.
    pub tool_output_expanded: bool,
    /// Ctrl+T (app.thinking.toggle / `hideThinkingBlock`): render thinking
    /// blocks as the collapsed `Thinking...` label instead of their content.
    pub hide_thinking: bool,
    /// Last Ctrl+C press time — two presses within 500ms quit (TS
    /// `handleCtrlC`); the first press clears the editor.
    pub last_ctrl_c: Option<std::time::Instant>,
    /// Hardware cursor position captured by `view()` for the line-level
    /// renderer (`line_screen`); consumed by the host after each frame.
    pub cursor_pos: Option<(u16, u16)>,
    // ── TS pendingMessagesContainer（排队消息展示，dock 顶部）────────
    /// 会话层排队中的 steering 文本（TS `session.getSteeringMessages()` 镜像，
    /// 由 QueueUpdate 事件驱动更新）。
    pub pending_steering: Vec<String>,
    /// 会话层排队中的 follow-up 文本（TS `session.getFollowUpMessages()`）。
    pub pending_follow_up: Vec<String>,
    /// TUI 层压缩期间排队等待的消息（TS `compactionQueuedMessages`：
    /// `(text, follow_up)` — follow_up=true 为 Alt+Enter 排队，false 为 Enter）。
    pub compaction_queue: Vec<(String, bool)>,
    /// 压缩进行中（TS CompactionStatusIndicator，status 区显示标签，
    /// Esc 中止压缩）。
    pub is_compacting: bool,
    /// 压缩原因（TS CompactionStatusIndicator 标签文案：manual /
    /// overflow / 其他）。
    pub compaction_manual: bool,
    pub compaction_overflow: bool,
    /// 重试倒计时（TS RetryStatusIndicator + CountdownTimer）：auto_retry_start /
    /// summarization_retry_scheduled 期间在 status 区显示，逐秒递减。
    pub retry_status: Option<RetryStatus>,
    // ── App-owned 文本选择（TS TuiAltScreen selection 子系统）──────────
    /// Drag/word/line 选择状态（anchor/focus、粒度、源文本快照）。
    pub selection: Selection,
    /// TS `fullscreenCopyOnSelect`（默认 `true`）：松手即写系统剪贴板。
    pub copy_on_select: bool,
    /// 上次渲染的转录区矩形（鼠标点 → 内容行映射）。
    pub body_area: Rect,
    /// 上次渲染的转录视口顶部（内容行偏移）。
    pub body_scroll: usize,
    /// 转录内容可滚动上限（auto-scroll 到达边界时停止）。
    pub body_max_scroll: usize,
    /// 转录内容总行数。
    pub content_height: usize,
    /// 上次渲染的整屏纯文本行（`SelSpace::Screen` 选择的源文本）。
    pub screen_lines: Vec<String>,
    /// 扩展工具自定义渲染（宿主注册；`None` = 全部走内置 renderer）。
    custom_tool_render: Option<CustomToolRenderFn>,
    // ── 渲染缓存（性能：流式输出 + 向上滚动时避免每帧重算整份转录）──────
    /// Cached derived layout per tool block id (height + wrapped bash rows).
    tool_layout_cache: HashMap<u64, (ToolLayoutKey, Arc<ToolLayoutData>)>,
    /// Jump-to-latest indicator hit rect from the last render (screen cells).
    pub scroll_to_end_rect: Option<Rect>,
}

/// 重试倒计时状态（TS RetryStatusIndicator）：`esc_aborts` 仅在 agent 自动
/// 重试（auto_retry_start，TS 会替换 onEscape → abortRetry）时为真；压缩/
/// 分支摘要的重试倒计时期间 Esc 仍走原链（TS 不替换 onEscape，压缩场景
/// 下 abortCompaction）。
pub struct RetryStatus {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub started_at: std::time::Instant,
    pub esc_aborts: bool,
}

impl Model {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            theme: Theme::default(),
            width,
            height,
            mode: AppMode::Chat,
            messages: Vec::new(),
            is_streaming: false,
            input: Input::new(),
            model_name: String::new(),
            tick: 0,
            active_tools: Vec::new(),
            dialog: None,
            completer: Completer::new(),
            scroll_offset: 0,
            auto_scroll: true,
            cwd: String::new(),
            git_branch: None,
            context_usage_pct: 0.0,
            context_usage_known: false,
            elapsed_secs: 0,
            next_block_id: 0,
            session_name: None,
            usage_totals: UsageTotals::default(),
            context_window: 0,
            auto_compact: true,
            thinking_level: None,
            provider: None,
            reasoning: false,
            available_provider_count: 0,
            using_subscription: false,
            experimental: false,
            widgets: Vec::new(),
            working_message: None,
            working_visible: true,
            show_header: true,
            tool_output_expanded: false,
            hide_thinking: false,
            last_ctrl_c: None,
            cursor_pos: None,
            pending_steering: Vec::new(),
            pending_follow_up: Vec::new(),
            compaction_queue: Vec::new(),
            is_compacting: false,
            compaction_manual: false,
            compaction_overflow: false,
            retry_status: None,
            selection: Selection::default(),
            copy_on_select: true,
            body_area: Rect::new(0, 0, 0, 0),
            body_scroll: 0,
            body_max_scroll: 0,
            content_height: 0,
            screen_lines: Vec::new(),
            custom_tool_render: None,
            tool_layout_cache: HashMap::new(),
            scroll_to_end_rect: None,
        }
    }

    /// Allocate the next stable block id.
    fn alloc_block_id(&mut self) -> u64 {
        let id = self.next_block_id;
        self.next_block_id = self.next_block_id.wrapping_add(1);
        id
    }

    /// Push a new message, allocating a stable block id.
    ///
    /// Adding content never changes follow state: if the user scrolled up,
    /// new messages (including the next assistant row of a streaming run)
    /// must not yank the viewport back to the bottom (TS ScrollView keeps
    /// `followingEnd` independent of child updates).
    pub fn push_message(&mut self, role: impl Into<String>, text: impl Into<String>) {
        let id = self.alloc_block_id();
        self.messages.push(Message::new(
            id,
            role,
            text,
            self.width as usize,
            &self.theme,
        ));
    }

    pub fn add_tool_call(&mut self, call_id: &str, name: &str, args: &str) {
        let id = self.alloc_block_id();
        self.active_tools.push(ToolCall {
            id,
            call_id: call_id.to_string(),
            name: name.to_string(),
            state: ToolCallState::Running,
            args: args.to_string(),
            output: String::new(),
            truncation: None,
            started_at: Some(std::time::Instant::now()),
            ended_at: None,
            details: None,
            revision: 0,
        });
    }

    /// 记录工具结果的 `details`（自定义渲染用）。
    pub fn set_tool_details(&mut self, call_id: &str, details: Option<serde_json::Value>) {
        if let Some(tool) = self
            .active_tools
            .iter_mut()
            .rev()
            .find(|t| t.call_id == call_id)
        {
            tool.details = details;
            tool.revision = tool.revision.wrapping_add(1);
        }
    }

    /// 注册扩展工具的自定义渲染回调（宿主启动/切会话时调用）。
    pub fn set_custom_tool_render(&mut self, render: Option<CustomToolRenderFn>) {
        self.custom_tool_render = render;
        self.tool_layout_cache.clear();
    }

    pub fn update_tool_call(&mut self, call_id: &str, state: ToolCallState) {
        if let Some(tool) = self
            .active_tools
            .iter_mut()
            .rev()
            .find(|t| t.call_id == call_id)
        {
            tool.state = state;
            tool.revision = tool.revision.wrapping_add(1);
        }
    }

    /// Replace a tool row's output with a full snapshot (the bridge sends
    /// the accumulated text on every update — appending would duplicate).
    /// The text is sanitized for display exactly like the TS renderers'
    /// `getTextOutput` (strip ANSI, drop binary control characters, remove
    /// `\r`) — the raw tool result keeps ANSI for the model, only the TUI
    /// display cleans it.
    pub fn set_tool_output(&mut self, call_id: &str, text: &str) {
        if let Some(tool) = self
            .active_tools
            .iter_mut()
            .rev()
            .find(|t| t.call_id == call_id)
        {
            tool.output = sanitize_output_text(text);
            tool.revision = tool.revision.wrapping_add(1);
        }
    }

    /// Rebuild the transcript from restored session history (TS
    /// `rebuildChatFromMessages` → `renderSessionItems`). Clears the current
    /// messages/tools and reprocesses `items` in order, so block ids — and
    /// therefore the interleaving of assistant messages and their tool rows
    /// — match a live run.
    pub fn hydrate_transcript(&mut self, items: &[TranscriptItem]) {
        self.messages.clear();
        self.active_tools.clear();
        self.tool_layout_cache.clear();
        self.next_block_id = 0;
        for item in items {
            match item {
                TranscriptItem::Message {
                    role,
                    text,
                    thinking,
                    stop_reason,
                    error_message,
                } => {
                    let id = self.alloc_block_id();
                    let mut msg = Message::new(
                        id,
                        role.clone(),
                        text.clone(),
                        self.width as usize,
                        &self.theme,
                    );
                    if !thinking.is_empty() {
                        msg.append_thinking(thinking);
                    }
                    msg.stop_reason = *stop_reason;
                    msg.error_message = error_message.clone();
                    self.messages.push(msg);
                }
                TranscriptItem::ToolStart {
                    call_id,
                    name,
                    args,
                } => {
                    self.add_tool_call(call_id, name, args);
                }
                TranscriptItem::ToolResult {
                    call_id,
                    is_error,
                    output,
                    truncation,
                    details,
                } => {
                    if let Some(tool) = self
                        .active_tools
                        .iter_mut()
                        .rev()
                        .find(|t| t.call_id == *call_id)
                    {
                        tool.state = if *is_error {
                            ToolCallState::Failed
                        } else {
                            ToolCallState::Done
                        };
                        tool.output = sanitize_output_text(output);
                        tool.truncation = truncation.clone();
                        tool.details = details.clone();
                        tool.revision = tool.revision.wrapping_add(1);
                    }
                }
            }
        }
        self.auto_scroll = true;
    }
}

// ============================================================================
// App-owned text selection (TS TuiAltScreen selection subsystem)
// ============================================================================

/// Double-click interval (TS `DOUBLE_CLICK_INTERVAL_MS`).
const DOUBLE_CLICK_INTERVAL_MS: u64 = 500;

/// Upper bound for the off-screen transcript capture used by text selection.
/// The TS original materializes the whole document (`scrollContentLines`) each
/// render; pi-rs only does it on a press, but guards against pathological
/// transcripts: beyond this size content-space selection is unavailable
/// (screen-space selection still works).
const MAX_SELECTION_CONTENT_ROWS: u16 = 20_000;

impl Model {
    /// Whether a non-empty selection is visible (TS `hasActiveSelection`).
    pub fn has_active_selection(&self) -> bool {
        self.selection.has_active()
    }

    /// The selected text (TS `getActiveSelectionText`).
    pub fn selection_text(&self) -> Option<String> {
        self.selection.text()
    }

    /// Apply the host's `fullscreenCopyOnSelect` setting.
    pub fn set_copy_on_select(&mut self, enabled: bool) {
        self.copy_on_select = enabled;
    }

    /// Current copy-on-select setting.
    pub fn copy_on_select(&self) -> bool {
        self.copy_on_select
    }

    /// Whether the drag autoscroll loop wants another tick.
    pub fn selection_auto_scroll_active(&self) -> bool {
        self.selection.auto_scroll_dir != 0
    }

    /// Route a non-wheel mouse event into the selection state machine
    /// (TS `handleSelectionMouseEvent`). Only the chat transcript owns mouse
    /// selection (overlays/editors keep their keyboard interaction).
    pub fn handle_mouse(&mut self, event: &MouseEvent) -> Vec<Cmd> {
        if !matches!(self.mode, AppMode::Chat) {
            return Vec::new();
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // TS `handleScrollToEndIndicatorMouseEvent`: clicking the
                // jump-to-latest label re-engages follow-end instead of
                // starting a text selection.
                if let Some(rect) = self.scroll_to_end_rect {
                    if event.column >= rect.x
                        && event.column < rect.x.saturating_add(rect.width)
                        && event.row >= rect.y
                        && event.row < rect.y.saturating_add(rect.height)
                    {
                        self.auto_scroll = true;
                        return Vec::new();
                    }
                }
                self.selection_press(event);
                Vec::new()
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.selection_drag(event);
                Vec::new()
            }
            MouseEventKind::Up(MouseButton::Left) => self.selection_release(event),
            _ => Vec::new(),
        }
    }

    /// Which coordinate space the pointer is in (TS: the scroll view under
    /// the pointer, otherwise screen coordinates).
    fn selection_space_at(&self, col: u16, row: u16) -> SelSpace {
        let area = self.body_area;
        if area.width > 0
            && area.height > 0
            && col >= area.left()
            && col < area.right()
            && row >= area.top()
            && row < area.bottom()
        {
            SelSpace::Content
        } else {
            SelSpace::Screen
        }
    }

    /// Map a mouse event to a selection point in `space` (TS
    /// `getSelectionPoint` / `getScrollSelectionPoint`): content rows clamp to
    /// the visible viewport then to the content range; screen points clamp to
    /// the terminal.
    fn selection_point(&self, space: SelSpace, event: &MouseEvent) -> SelPoint {
        match space {
            SelSpace::Content => {
                let area = self.body_area;
                let rel = (event.row as i32 - area.top() as i32)
                    .clamp(0, area.height.saturating_sub(1) as i32)
                    as usize;
                let row = (self.body_scroll + rel).min(self.content_height.saturating_sub(1));
                let col = event
                    .column
                    .saturating_sub(area.left())
                    .min(area.width.saturating_sub(1));
                SelPoint::character(SelSpace::Content, row, col)
            }
            SelSpace::Screen => {
                let row = (event.row as usize).min(self.height.saturating_sub(1) as usize);
                let col = event.column.min(self.width.saturating_sub(1));
                SelPoint::character(SelSpace::Screen, row, col)
            }
        }
    }

    /// Double/triple-click detection (TS `getClickCount`): a repeated click on
    /// the same word within 500ms cycles 1 → 2 → 3.
    fn selection_click_count(&mut self, point: &SelPoint, word: Option<(u16, u16)>) -> u8 {
        let now = std::time::Instant::now();
        let count = match (word, self.selection.last_click.as_ref()) {
            (Some((word_start, word_end)), Some(previous))
                if now.duration_since(previous.timestamp)
                    <= std::time::Duration::from_millis(DOUBLE_CLICK_INTERVAL_MS)
                    && previous.space == point.space
                    && previous.row == point.row
                    && previous.word_start == word_start
                    && previous.word_end == word_end =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.selection.last_click = word.map(|(word_start, word_end)| ClickTarget {
            timestamp: now,
            count,
            space: point.space,
            row: point.row,
            word_start,
            word_end,
        });
        count
    }

    /// Primary-button press: anchor the selection and resolve the word/line
    /// range for the current click count (TS `handleSelectionMouseEvent`
    /// press branch).
    fn selection_press(&mut self, event: &MouseEvent) {
        let space = self.selection_space_at(event.column, event.row);
        let (lines, max_col) = match space {
            SelSpace::Content => (transcript_content_lines(self), self.body_area.width),
            SelSpace::Screen => (self.screen_lines.clone(), self.width),
        };
        self.selection.source_lines = lines;
        self.selection.source_max_col = max_col;
        self.selection.press_active = true;
        self.selection.dragged = false;
        self.selection.auto_scroll_dir = 0;
        self.selection.drag_pointer = None;
        let anchor = self.selection_point(space, event);
        // Clone the line: the click counter mutably borrows the selection.
        let line = self
            .selection
            .source_lines
            .get(anchor.row)
            .cloned()
            .unwrap_or_default();
        let word = word_range(&line, anchor.col);
        let click_count = self.selection_click_count(&anchor, word);
        let range = match click_count {
            2 => word.map(|(start, end)| {
                (
                    SelPoint {
                        col: start,
                        ..anchor
                    },
                    SelPoint {
                        col: end,
                        boundary: true,
                        ..anchor
                    },
                )
            }),
            3 => {
                let (start, end) = line_range(&line);
                Some((
                    SelPoint {
                        col: start,
                        ..anchor
                    },
                    SelPoint {
                        col: end,
                        boundary: true,
                        ..anchor
                    },
                ))
            }
            _ => None,
        };
        self.selection.granularity = match (click_count, range.is_some()) {
            (2, true) => Granularity::Word,
            (3, true) => Granularity::Line,
            _ => Granularity::Character,
        };
        self.selection.initial_range = range;
        self.selection.anchor = Some(range.map(|r| r.0).unwrap_or(anchor));
        self.selection.focus = Some(range.map(|r| r.1).unwrap_or(anchor));
    }

    /// Primary-button drag: extend the focus and (transcript only) arm the
    /// viewport-edge autoscroll (TS drag branch).
    fn selection_drag(&mut self, event: &MouseEvent) {
        let Some(anchor) = self.selection.anchor else {
            return;
        };
        if !self.selection.press_active {
            return;
        }
        self.selection.dragged = true;
        self.selection.last_click = None;
        let point = self.selection_point(anchor.space, event);
        self.selection.update_focus(point);
        self.update_selection_auto_scroll(event);
    }

    /// Arm/clear the autoscroll direction while dragging past the transcript
    /// viewport edge (TS `updateSelectionAutoScroll`).
    fn update_selection_auto_scroll(&mut self, event: &MouseEvent) {
        let Some(anchor) = self.selection.anchor else {
            self.selection.auto_scroll_dir = 0;
            return;
        };
        if anchor.space != SelSpace::Content || self.body_area.height == 0 {
            self.selection.auto_scroll_dir = 0;
            return;
        }
        self.selection.drag_pointer = Some((event.column, event.row));
        let top = self.body_area.top();
        let bottom = self.body_area.bottom().saturating_sub(1);
        self.selection.auto_scroll_dir = if event.row <= top {
            -1
        } else if event.row >= bottom {
            1
        } else {
            0
        };
    }

    /// Advance a held drag by one row (TS `autoScrollSelection`, driven by the
    /// 50ms timer there and by the tick here). Returns whether the view moved.
    pub fn selection_auto_scroll(&mut self) -> bool {
        let direction = self.selection.auto_scroll_dir;
        if direction == 0 {
            return false;
        }
        let Some(anchor) = self.selection.anchor else {
            self.selection.auto_scroll_dir = 0;
            return false;
        };
        if anchor.space != SelSpace::Content {
            self.selection.auto_scroll_dir = 0;
            return false;
        }
        let current = self.body_scroll as i64;
        let max = self.body_max_scroll as i64;
        let next = (current + direction as i64).clamp(0, max);
        if next == current {
            self.selection.auto_scroll_dir = 0;
            self.selection.drag_pointer = None;
            return false;
        }
        if direction < 0 {
            self.auto_scroll = false;
        }
        self.scroll_offset = next as usize;
        // Keep the projection metadata in sync when several autoscroll steps
        // run between renders (the tick loop redraws every step, but tests and
        // fast ticks may not).
        self.body_scroll = next as usize;
        if next >= max {
            self.auto_scroll = true;
        }
        if let Some((x, y)) = self.selection.drag_pointer {
            let area = self.body_area;
            let rel = (y as i32 - area.top() as i32).clamp(0, area.height.saturating_sub(1) as i32)
                as usize;
            let row = (next as usize + rel).min(self.content_height.saturating_sub(1));
            let col = x
                .saturating_sub(area.left())
                .min(area.width.saturating_sub(1));
            self.selection
                .update_focus(SelPoint::character(SelSpace::Content, row, col));
        }
        true
    }

    /// Primary-button release: stop the drag, copy on select when enabled
    /// (TS release branch).
    fn selection_release(&mut self, event: &MouseEvent) -> Vec<Cmd> {
        if !self.selection.press_active {
            return Vec::new();
        }
        self.selection.press_active = false;
        self.selection.auto_scroll_dir = 0;
        self.selection.drag_pointer = None;
        let Some(anchor) = self.selection.anchor else {
            return Vec::new();
        };
        let point = self.selection_point(anchor.space, event);
        self.selection.update_focus(point);
        let mut cmds = Vec::new();
        if self.copy_on_select {
            if let Some(text) = self.selection.text() {
                cmds.push(Cmd::CopySelection(text));
            }
        }
        cmds
    }
}

// ============================================================================
// Msg
// ============================================================================

pub enum Msg {
    Key(KeyEvent),
    Resize(u16, u16),
    Paste(String),
    /// Non-wheel mouse events (press / drag / release) for app-owned text
    /// selection (TS `handleMouseEvent`).
    Mouse(MouseEvent),
    /// Terminal focus loss (`?1004h`) — cancels an in-progress selection grip
    /// (TS `FOCUS_OUT`).
    FocusLost,
    /// TS `fullscreenCopyOnSelect` setting pushed in by the host.
    SetCopyOnSelect(bool),
    NewMessage(String, String),
    StreamText(String),
    /// Streaming thinking delta for the current assistant row (TS
    /// `thinking_delta` → AssistantMessageComponent thinking block).
    StreamThinking(String),
    StreamEnd,
    /// Finalize the streaming assistant message with the provider's final
    /// content, terminal stop reason and error message (TS `message_end` →
    /// `updateContent(finalMessage)`).
    MessageEnd {
        text: String,
        thinking: String,
        stop_reason: Option<StopReason>,
        error_message: Option<String>,
    },
    OpenEditor(String, String),
    EditorDone(String),
    /// Open a masked single-line input (e.g. `/login` API keys): the value is
    /// captured in memory and rendered as one bullet per character.
    OpenSecretInput(String, String),
    SecretInputDone,
    ToolStart(String, String, String),
    ToolEnd(String, String, bool),
    Tick,
    ScrollUp(u16),
    ScrollDown(u16),
    ScrollToBottom,
    ShowDialog(Dialog),
    DismissDialog,
    DialogNext,
    DialogPrev,
    DialogConfirm,
    SetGitBranch(Option<String>),
    SetContextUsage(f64),
    SetContextUsageKnown(bool),
    SetElapsed(u64),
    SetModelName(String),
    /// `/reload`: replace the slash-command completion list after resources
    /// were rediscovered (skills, prompt templates, extensions).
    SetCompletionCommands(Vec<crate::components::CompletionCommand>),
    SetEditorText(String),
    ExitSelect,
    SetToolOutput(String, String, String),
    /// `(tool_call_id, details)` — 工具结果的 `details`（自定义渲染用）。
    SetToolDetails(String, Option<serde_json::Value>),
    SetToolTruncation(String, Option<ToolTruncation>),
    ClearScreen,
    InputNewline,
    Cancel,
    /// Agent run 生命周期（TS `isStreaming = _isAgentRunActive`）：run 开始
    /// 置位（含排队消息消费触发的续跑），结束复位。MessageEnd 只停单条
    /// 消息的 spinner，run 级别的 spinner 由这两个事件驱动。
    AgentStart,
    AgentEnd,
    // ── TS footer/header data ────────────────────────────────────────────
    SetSessionName(Option<String>),
    SetUsageTotals(UsageTotals),
    SetContextWindow(u64),
    SetThinkingLevel(Option<String>),
    SetProvider(Option<String>),
    SetReasoning(bool),
    SetUsingSubscription(bool),
    /// Ctrl+O (app.tools.expand): toggle the startup header and tool
    /// output expansion.
    ToggleToolExpansion,
    /// Session auto-compaction state (TS settings selector "Auto-compact"
    /// → `session.setAutoCompactionEnabled` + footer ` (auto)`).
    SetAutoCompact(bool),
    /// Thinking-block visibility (TS `app.thinking.toggle` /
    /// `hideThinkingBlock` setting).
    SetHideThinking(bool),
    /// Autocomplete dropdown max visible rows (TS "Autocomplete max items").
    SetCompletionMaxVisible(usize),
    /// `ui.setWidget(key, lines?, {placement})` — `lines: None` removes the
    /// widget (TS `setWidget(key, undefined)`).
    SetWidget {
        key: String,
        lines: Option<Vec<String>>,
        below_editor: bool,
    },
    /// `ui.setWorkingMessage(text)` — `None` restores the default.
    SetWorkingMessage(Option<String>),
    /// `ui.setWorkingVisible(bool)`.
    SetWorkingVisible(bool),
    /// Switch the active palette (the `/theme` command). Replaces the
    /// `Theme` wholesale so every surface re-reads its colors next frame.
    SetTheme(Theme),
    /// 宿主异步计算的补全候选回填（`seq` 对齐 [`crate::components::Completer::request_seq`]，
    /// 过期结果被丢弃，等价 TS AbortController）。
    CompletionResults {
        seq: u64,
        items: Vec<CompletionItem>,
    },
    // ── TS 排队消息 / 压缩状态（消息排队对齐）──────────────────────────
    /// 会话层排队镜像更新（TS `queue_update` 事件 → `updatePendingMessagesDisplay`）。
    SetPendingQueues {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    /// 压缩期间排队一条消息（TS `queueCompactionMessage`：入 TUI 层
    /// compaction 队列，压缩结束后 flush）。
    QueueCompactionMessage {
        text: String,
        follow_up: bool,
    },
    /// 压缩开始（TS `compaction_start` → CompactionStatusIndicator）。
    CompactionStart {
        manual: bool,
        overflow: bool,
    },
    /// 压缩结束（TS `compaction_end` → 恢复 onEscape + 状态提示 +
    /// flushCompactionQueue）。
    CompactionEnd {
        will_retry: bool,
        aborted: bool,
        manual: bool,
        error_message: Option<String>,
    },
    /// 重试倒计时（TS RetryStatusIndicator + CountdownTimer：
    /// `auto_retry_start` / `summarization_retry_scheduled`；后者附带
    /// error_message 需要 showError）。
    RetryCountdown {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: Option<String>,
        esc_aborts: bool,
    },
    /// 重试结束（TS `auto_retry_end`：清指示器；失败时 showError）。
    RetryEnd {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    /// 摘要重试的一次尝试开始（TS `summarization_retry_attempt_start`：清
    /// 倒计时，回落压缩指示器）。
    RetryAttemptStart,
    /// 摘要重试循环结束（TS `summarization_retry_finished`：清倒计时）。
    RetryLoopEnd,
}

// ============================================================================
// Update
// ============================================================================

pub fn update(model: &mut Model, msg: Msg) -> Vec<Cmd> {
    match msg {
        Msg::Key(key) => {
            let mut cmds = handle_key(model, key);
            if let Some(cmd) = completion_request_after_key(model, &key) {
                cmds.push(cmd);
            }
            cmds
        }
        Msg::CompletionResults { seq, items } => {
            if items.is_empty() {
                if seq == model.completer.request_seq {
                    // 对齐 TS getSuggestions 返回 null：无候选 → 关闭弹窗。
                    model.completer.deactivate();
                }
            } else {
                model.completer.apply_results(seq, items);
            }
            vec![]
        }
        Msg::Resize(w, h) => {
            model.width = w;
            model.height = h;
            vec![]
        }
        Msg::Mouse(m) => model.handle_mouse(&m),
        Msg::FocusLost => {
            // TS FOCUS_OUT: only an in-progress grip is cancelled; a completed
            // selection survives focus changes. The click tracker is always
            // dropped so a click after refocusing is not treated as a double
            // click.
            model.selection.last_click = None;
            if model.selection.press_active {
                model.selection.clear();
            }
            vec![]
        }
        Msg::SetCopyOnSelect(enabled) => {
            model.copy_on_select = enabled;
            vec![]
        }
        Msg::Paste(text) => {
            if let AppMode::Secret { value, .. } = &mut model.mode {
                value.push_str(&normalize_secret_paste(&text));
            } else {
                model.input.handle_paste(&text);
            }
            vec![]
        }
        Msg::NewMessage(role, text) => {
            model.push_message(role, text);
            vec![]
        }
        Msg::StreamText(delta) => {
            if let Some(m) = model.messages.last_mut() {
                m.text.push_str(&delta);
                m.md.append_text(&delta);
            }
            vec![]
        }
        Msg::StreamThinking(delta) => {
            if let Some(m) = model.messages.last_mut() {
                m.append_thinking(&delta);
            }
            vec![]
        }
        Msg::MessageEnd {
            text,
            thinking,
            stop_reason,
            error_message,
        } => {
            if let Some(m) = model.messages.last_mut() {
                // Some provider wrappers synthesize an empty terminal error
                // after streaming partial content. TS keeps the accumulated
                // output; never erase visible partial text/thinking with an
                // empty terminal payload.
                let keep_streamed_text = text.trim().is_empty() && !m.text.is_empty();
                if !keep_streamed_text {
                    m.text = text;
                    m.md = Markdown::with_theme(&m.text, model.width as usize, &model.theme);
                }
                let keep_streamed_thinking = thinking.trim().is_empty() && !m.thinking.is_empty();
                if !keep_streamed_thinking {
                    m.thinking = thinking;
                    m.thinking_md =
                        Markdown::with_theme(&m.thinking, model.width as usize, &model.theme);
                }
                m.stop_reason = stop_reason;
                m.error_message = error_message;
            }
            // is_streaming 由 AgentStart/AgentEnd（run 级生命周期，TS
            // `isStreaming = _isAgentRunActive`）驱动：同一 run 的多条消息
            // 与工具执行之间保持 spinner，不随单条 MessageEnd 复位。
            vec![]
        }
        Msg::StreamEnd => {
            model.is_streaming = false;
            vec![]
        }
        Msg::AgentStart => {
            model.is_streaming = true;
            vec![]
        }
        Msg::AgentEnd => {
            model.is_streaming = false;
            vec![]
        }
        Msg::SetPendingQueues {
            steering,
            follow_up,
        } => {
            model.pending_steering = steering;
            model.pending_follow_up = follow_up;
            vec![]
        }
        Msg::QueueCompactionMessage { text, follow_up } => {
            model.compaction_queue.push((text, follow_up));
            vec![]
        }
        Msg::CompactionStart { manual, overflow } => {
            model.is_compacting = true;
            model.compaction_manual = manual;
            model.compaction_overflow = overflow;
            vec![]
        }
        Msg::CompactionEnd { .. } => {
            model.is_compacting = false;
            vec![]
        }
        Msg::RetryCountdown {
            attempt,
            max_attempts,
            delay_ms,
            error_message: _,
            esc_aborts,
        } => {
            model.retry_status = Some(RetryStatus {
                attempt,
                max_attempts,
                delay_ms,
                started_at: std::time::Instant::now(),
                esc_aborts,
            });
            vec![]
        }
        Msg::RetryEnd { .. } => {
            model.retry_status = None;
            vec![]
        }
        Msg::RetryAttemptStart | Msg::RetryLoopEnd => {
            model.retry_status = None;
            vec![]
        }
        Msg::OpenEditor(title, text) => {
            model.mode = AppMode::Editor {
                editor: Box::new(Editor::new(&text)),
                title,
            };
            vec![]
        }
        Msg::EditorDone(_) => {
            model.mode = AppMode::Chat;
            vec![]
        }
        Msg::OpenSecretInput(title, message) => {
            model.mode = AppMode::Secret {
                title,
                message,
                value: String::new(),
            };
            vec![]
        }
        Msg::SecretInputDone => {
            model.mode = AppMode::Chat;
            vec![]
        }
        Msg::ToolStart(call_id, name, args) => {
            model.add_tool_call(&call_id, &name, &args);
            vec![]
        }
        Msg::ToolEnd(call_id, _name, is_error) => {
            model.update_tool_call(
                &call_id,
                if is_error {
                    ToolCallState::Failed
                } else {
                    ToolCallState::Done
                },
            );
            if let Some(t) = model
                .active_tools
                .iter_mut()
                .rev()
                .find(|t| t.call_id == call_id)
            {
                t.ended_at = Some(std::time::Instant::now());
                t.revision = t.revision.wrapping_add(1);
            }
            vec![]
        }
        Msg::Tick => {
            model.tick += 1;
            vec![]
        }
        // TS ScrollView: `scroll_offset` = viewport-top offset (0 = top, max =
        // bottom); ScrollUp decreases it, ScrollDown increases. Reaching the
        // bottom re-engages follow (clamp+re-engage in render_body).
        Msg::ScrollUp(amount) => {
            model.auto_scroll = false;
            model.scroll_offset = model.scroll_offset.saturating_sub(amount as usize);
            vec![]
        }
        Msg::ScrollDown(amount) => {
            model.scroll_offset = model.scroll_offset.saturating_add(amount as usize);
            vec![]
        }
        Msg::ScrollToBottom => {
            model.auto_scroll = true;
            vec![]
        }
        Msg::ShowDialog(d) => {
            model.dialog = Some(d);
            vec![]
        }
        Msg::DismissDialog => {
            model.dialog = None;
            vec![]
        }
        Msg::DialogNext => {
            if let Some(ref mut d) = model.dialog {
                if d.selected + 1 < d.buttons.len() {
                    d.selected += 1;
                }
            }
            vec![]
        }
        Msg::DialogPrev => {
            if let Some(ref mut d) = model.dialog {
                if d.selected > 0 {
                    d.selected -= 1;
                }
            }
            vec![]
        }
        Msg::DialogConfirm => {
            model.dialog.take();
            vec![]
        }
        Msg::SetGitBranch(b) => {
            model.git_branch = b;
            vec![]
        }
        Msg::SetContextUsage(p) => {
            model.context_usage_pct = p;
            model.context_usage_known = true;
            vec![]
        }
        Msg::SetContextUsageKnown(known) => {
            model.context_usage_known = known;
            vec![]
        }
        Msg::SetElapsed(s) => {
            model.elapsed_secs = s;
            vec![]
        }
        Msg::SetModelName(name) => {
            model.model_name = name;
            vec![]
        }
        Msg::SetSessionName(name) => {
            model.session_name = name;
            vec![]
        }
        Msg::SetUsageTotals(totals) => {
            model.usage_totals = totals;
            vec![]
        }
        Msg::SetContextWindow(w) => {
            model.context_window = w;
            vec![]
        }
        Msg::SetThinkingLevel(level) => {
            model.thinking_level = level;
            vec![]
        }
        Msg::SetProvider(provider) => {
            model.provider = provider;
            vec![]
        }
        Msg::SetReasoning(on) => {
            model.reasoning = on;
            vec![]
        }
        Msg::SetUsingSubscription(on) => {
            model.using_subscription = on;
            vec![]
        }
        Msg::SetCompletionCommands(commands) => {
            model.completer.set_commands(commands);
            vec![]
        }
        Msg::ToggleToolExpansion => {
            model.tool_output_expanded = !model.tool_output_expanded;
            vec![]
        }
        Msg::SetWidget {
            key,
            lines,
            below_editor,
        } => {
            model.widgets.retain(|w| w.key != key);
            if let Some(lines) = lines.filter(|l| !l.is_empty()) {
                model.widgets.push(WidgetBlock {
                    key,
                    lines,
                    below_editor,
                });
            }
            vec![]
        }
        Msg::SetWorkingMessage(message) => {
            model.working_message = message;
            vec![]
        }
        Msg::SetWorkingVisible(visible) => {
            model.working_visible = visible;
            vec![]
        }
        Msg::SetAutoCompact(enabled) => {
            model.auto_compact = enabled;
            vec![]
        }
        Msg::SetHideThinking(hidden) => {
            model.hide_thinking = hidden;
            vec![]
        }
        Msg::SetCompletionMaxVisible(max) => {
            model.completer.set_max_visible(max);
            vec![]
        }
        Msg::SetTheme(theme) => {
            model.theme = theme;
            // Re-colour every existing block for the new palette (TS drives the
            // global `theme`; blocks repaint on the next render).
            for m in &mut model.messages {
                m.md.set_theme(&model.theme);
                m.thinking_md.set_theme(&model.theme);
            }
            model.tool_layout_cache.clear();
            vec![]
        }
        Msg::SetEditorText(text) => {
            model.input.set_value(&text);
            vec![]
        }
        Msg::ExitSelect => {
            model.mode = AppMode::Chat;
            vec![]
        }
        Msg::SetToolOutput(call_id, _name, text) => {
            model.set_tool_output(&call_id, &text);
            vec![]
        }
        Msg::SetToolDetails(call_id, details) => {
            model.set_tool_details(&call_id, details);
            vec![]
        }
        Msg::SetToolTruncation(call_id, truncation) => {
            if let Some(t) = model
                .active_tools
                .iter_mut()
                .rev()
                .find(|t| t.call_id == call_id)
            {
                t.truncation = truncation;
                t.revision = t.revision.wrapping_add(1);
            }
            vec![]
        }
        Msg::ClearScreen => {
            model.messages.clear();
            model.active_tools.clear();
            model.tool_layout_cache.clear();
            model.scroll_offset = 0;
            vec![]
        }
        Msg::InputNewline => {
            model.input.insert_char('\n');
            vec![]
        }
        Msg::Cancel => {
            model.mode = AppMode::Chat;
            vec![]
        }
    }
}

// ============================================================================
// Handle key
// ============================================================================

fn handle_key(model: &mut Model, key: KeyEvent) -> Vec<Cmd> {
    use crossterm::event::KeyCode;
    // Release events must not be processed as presses (duplicate chars /
    // Ctrl toggles). The shipped interactive loop filters them, but the public
    // `app::run` path forwards them.
    if key.kind != crossterm::event::KeyEventKind::Press {
        return vec![];
    }
    if model.completer.visible {
        match key.code {
            KeyCode::Down => {
                model.completer.next();
                return vec![];
            }
            KeyCode::Up => {
                model.completer.prev();
                return vec![];
            }
            // TS `tui.input.tab` / `tui.select.confirm`：Tab/Enter 都应用
            // 选中项（TS 中 Tab 是"应用"，不是"下一个"；Down 才是下一个）。
            KeyCode::Tab | KeyCode::Enter => {
                if model.completer.has_fresh_results() {
                    let input = CompletionInput {
                        value: model.input.value(),
                        cursor_byte: model.input.cursor_pos(),
                    };
                    if let Some((new_value, new_cursor)) = model.completer.apply_selected(input) {
                        model
                            .input
                            .set_value_preserving_pastes_with_cursor(&new_value, new_cursor);
                    }
                }
                model.completer.deactivate();
                return vec![];
            }
            KeyCode::Esc => {
                model.completer.deactivate();
                return vec![];
            }
            // Typing/editing keys fall through to the normal path below,
            // which inserts the character; `completion_request_after_key`
            // then re-queries（等价 TS updateAutocomplete）。
            _ => {}
        }
    }
    // Ctrl+O: toggle tool output expansion + the startup header (TS
    // `app.tools.expand`).
    if key.code == KeyCode::Char('o') && key.modifiers == crossterm::event::KeyModifiers::CONTROL {
        model.tool_output_expanded = !model.tool_output_expanded;
        return vec![];
    }
    // 应用级快捷键（Ctrl+C/Ctrl+V/Ctrl+X）只在下栏编辑器聚焦时生效
    // ——TS 把它们注册在 defaultEditor（CustomEditor.handleInput）上；对话框/
    // 选择器各自处理自己的键（对话框 Editor 的 ctrl+d/v/x 由 textarea 原生
    // 处理：delete-char-forward / 剪贴板粘贴 / 剪切选区）。
    if matches!(model.mode, AppMode::Chat) {
        // Ctrl+X: app.message.copy（TS `handleCopyCommand({preferSelection:true})`）
        // ——copy-on-select 关闭时优先复制当前选区（TS 只在 `!copyOnSelect &&
        // hasActiveSelection` 时走选区分支），否则复制最后一条 assistant
        // 消息（宿主 interactive 模式的 agent 任务）。
        if key.code == KeyCode::Char('x')
            && key.modifiers == crossterm::event::KeyModifiers::CONTROL
        {
            if !model.copy_on_select {
                if let Some(text) = model.selection.text() {
                    return vec![Cmd::CopySelection(text)];
                }
            }
            return vec![Cmd::CopyLastMessage];
        }
        // Ctrl+C: app.clear（对齐 TS `handleCtrlC`）——500ms 内连按两次退出，
        // 否则清空编辑器并关闭补全弹窗（TS setText 会 cancelAutocomplete）。
        // 单次按下时若 run 仍在进行，额外请求宿主中止（pi-rs 超集，见
        // DEVIATIONS.md）。
        if key.code == KeyCode::Char('c')
            && key.modifiers == crossterm::event::KeyModifiers::CONTROL
        {
            let now = std::time::Instant::now();
            if model
                .last_ctrl_c
                .map(|t| now.duration_since(t) < std::time::Duration::from_millis(500))
                .unwrap_or(false)
            {
                model.last_ctrl_c = None;
                return vec![Cmd::Quit];
            }
            model.last_ctrl_c = Some(now);
            model.input.clear();
            model.completer.deactivate();
            if model.is_streaming || !model.active_tools.is_empty() {
                model.is_streaming = false;
                return vec![Cmd::AbortRun];
            }
            return vec![];
        }
        // Esc（TS `onEscape`，永不退出）：自动重试退避 → 中止退避；压缩中 →
        // 中止压缩；流式/工具运行 → 中止 run 并还原排队消息；bash 运行 →
        // 中止 bash；空闲 → no-op（默认 tree/fork 选择器未实现，见
        // DEVIATIONS.md）。补全弹窗打开时已在上方优先处理。
        if key.code == KeyCode::Esc {
            if model.retry_status.as_ref().is_some_and(|r| r.esc_aborts) {
                return vec![Cmd::AbortRetry];
            }
            if model.is_compacting {
                return vec![Cmd::AbortCompaction];
            }
            if model.is_streaming || !model.active_tools.is_empty() {
                model.is_streaming = false;
                model.pending_steering.clear();
                model.pending_follow_up.clear();
                let current = model.input.value().to_string();
                return vec![Cmd::AbortRunAndClearQueues(current)];
            }
            if model
                .active_tools
                .iter()
                .any(|t| t.name == "bash" && matches!(t.state, ToolCallState::Running))
            {
                return vec![Cmd::AbortBash];
            }
            return vec![];
        }
        // Ctrl+D: the app.exit intercept is gone (see DEVIATIONS.md); falls
        // through to Chat's delete-char-forward.
        // Ctrl+V: paste an image if the clipboard holds one (temp-file path
        // inserted), else paste text via `handle_paste` (normalized/folded).
        if key.code == KeyCode::Char('v')
            && key.modifiers == crossterm::event::KeyModifiers::CONTROL
        {
            // TS: when the clipboard holds an image, it is used exclusively
            // (a failed temp-file write is silently ignored, no text fallback).
            if let Some(image) = crate::clipboard::read_clipboard_image() {
                if let Some(path) = crate::clipboard::write_clipboard_image_temp_file(&image) {
                    model.input.insert_str(&path);
                }
                return vec![];
            }
            if let Some(text) = crate::clipboard::read_clipboard_text() {
                model.input.handle_paste(&text);
            }
            return vec![];
        }
    }
    match &mut model.mode {
        AppMode::Chat => {
            // Ctrl/Alt+char chords route through the vendored readline keymap
            // (Ctrl+A/E/B/F/K/U/W/D/H, Alt+B/F/W); unmapped chords are swallowed,
            // never inserted as letters. Ctrl+B abort-bash is handled upstream.
            // TS `tui.input.newLine` binds Ctrl+J to a newline; the readline
            // keymap has no Ctrl+J command and would otherwise swallow it.
            if key.code == KeyCode::Char('j')
                && key.modifiers == crossterm::event::KeyModifiers::CONTROL
            {
                model.input.insert_char('\n');
                return vec![];
            }
            let editing_chord = matches!(key.code, KeyCode::Char(_))
                && key.modifiers.intersects(
                    crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT,
                );
            if editing_chord && model.input.handle_readline_key(&key) {
                return vec![];
            }
            match key.code {
                KeyCode::Char(c) => {
                    // Plain characters always insert (TS editor behavior). Scroll
                    // top/bottom are Home/End (`tui.altScreen.top/bottom`), never
                    // vim-style `gg`/`G` — those are not bindings in the original
                    // and used to swallow a leading `g`/`G`.
                    model.input.insert_char(c);
                }
                KeyCode::Backspace => {
                    model.input.backspace();
                }
                KeyCode::Tab => {
                    // Tab 触发补全（对齐 TS `handleTabCompletion`）：请求在
                    // `completion_request_after_key` 里按 force 处理。
                }
                KeyCode::Enter => {
                    if key.modifiers == crossterm::event::KeyModifiers::SHIFT
                        || key.modifiers == crossterm::event::KeyModifiers::ALT
                    {
                        model.input.insert_char('\n');
                    } else {
                        model.input.clear();
                        model.completer.deactivate();
                    }
                }
                KeyCode::Delete => model.input.delete(),
                KeyCode::Left => model.input.move_left(),
                KeyCode::Right => model.input.move_right(),
                // 空输入时方向键滚动 transcript（TS ScrollView 语义）：
                // Up/PageUp/Home 看更早内容（offset 减），Down/PageDown/End 看
                // 更新内容（offset 增，到底恢复跟随）。
                KeyCode::Up => {
                    if model.input.value().is_empty() {
                        model.scroll_offset = model.scroll_offset.saturating_sub(1);
                        model.auto_scroll = false;
                    } else {
                        model.input.move_up();
                    }
                }
                KeyCode::Down => {
                    if model.input.value().is_empty() {
                        model.scroll_offset = model.scroll_offset.saturating_add(1);
                    } else {
                        model.input.move_down();
                    }
                }
                KeyCode::Home => {
                    if model.input.value().is_empty() {
                        model.scroll_offset = 0;
                        model.auto_scroll = false;
                    }
                    model.input.move_home();
                }
                KeyCode::End => {
                    if model.input.value().is_empty() {
                        model.auto_scroll = true;
                    }
                    model.input.move_end();
                }
                KeyCode::PageUp => {
                    // v0.87.1 scrolls `viewportHeight - PAGE_SCROLL_OVERLAP`
                    // (4), not a hardcoded 20 rows.
                    let page = model.body_area.height.saturating_sub(4).max(1) as usize;
                    model.scroll_offset = model.scroll_offset.saturating_sub(page);
                    model.auto_scroll = false;
                }
                KeyCode::PageDown => {
                    let page = model.body_area.height.saturating_sub(4).max(1) as usize;
                    model.scroll_offset = model.scroll_offset.saturating_add(page);
                }
                _ => {}
            }
        }
        AppMode::Select { list } => {
            list.handle_key(&key);
        }
        AppMode::Editor { editor, .. } => {
            editor.handle_key(&key);
        }
        // Masked secret input: printable characters append, Backspace removes.
        // Submitting/cancelling is handled by the host (pi-coding-agent), which
        // owns the pending-login state.
        AppMode::Secret { value, .. } => match key.code {
            KeyCode::Char('v') if key.modifiers == crossterm::event::KeyModifiers::CONTROL => {
                if let Some(text) = crate::clipboard::read_clipboard_text() {
                    value.push_str(&normalize_secret_paste(&text));
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.intersects(
                    crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT,
                ) =>
            {
                value.push(c);
            }
            KeyCode::Backspace => {
                value.pop();
            }
            _ => {}
        },
        // Panels own their key handling in the host (pi-coding-agent).
        AppMode::Panel { .. } => {}
    }
    vec![]
}

// ============================================================================
// Completion trigger context（对齐 TS editor.ts 触发规则 + getSuggestions）
// ============================================================================

/// 从当前输入文本推断补全上下文（TS `getSuggestions` 的前缀判定）。
/// 返回 `(trigger, prefix, query, command, debounce_ms)`；`None` = 不应补全。
fn completion_context(
    text: &str,
    force: bool,
) -> Option<(CompletionTrigger, String, String, Option<String>, u64)> {
    // `/` 行首：命令名（无空格）或命令参数（有空格）。
    if let Some(after) = text.strip_prefix('/') {
        if let Some(space) = after.find(' ') {
            let (cmd, arg) = (&after[..space], &after[space + 1..]);
            return Some((
                CompletionTrigger::Argument,
                arg.to_string(),
                arg.to_string(),
                Some(cmd.to_string()),
                0,
            ));
        }
        return Some((
            CompletionTrigger::Slash,
            text.to_string(),
            after.to_string(),
            None,
            0,
        ));
    }

    // `@` token（行首或空白后，对齐 TS `extractAtPrefix` + token 边界触发）。
    if let Some((prefix, raw)) = at_token_prefix(text) {
        return Some((CompletionTrigger::At, prefix, raw, None, 20));
    }

    // Tab 强制：非 slash 上下文 → 路径/附件补全（TS forceFileAutocomplete）。
    if force {
        let last = crate::completion::find_last_delimiter(text);
        let start = last.unwrap_or(0);
        let token = &text[start..];
        if !token.is_empty() {
            return Some((
                CompletionTrigger::At,
                token.to_string(),
                token.to_string(),
                None,
                0,
            ));
        }
    }
    None
}

/// `@` token 前缀（对齐 TS `extractAtPrefix`）：`@"..."` 或 token 边界 `@...`。
fn at_token_prefix(text: &str) -> Option<(String, String)> {
    if let Some(q) = crate::completion::extract_quoted_prefix(text) {
        if let Some(raw) = q.strip_prefix("@\"") {
            let prefix = q.clone();
            return Some((prefix, raw.to_string()));
        }
    }
    let last = crate::completion::find_last_delimiter(text);
    let start = last.unwrap_or(0);
    if text.as_bytes().get(start) == Some(&b'@') {
        let prefix = text[start..].to_string();
        return Some((prefix.clone(), prefix[1..].to_string()));
    }
    None
}

/// 输入变化后：若补全上下文成立则发起一次异步请求；不成立则关闭弹窗。
fn completion_request_after_key(model: &mut Model, key: &KeyEvent) -> Option<Cmd> {
    let force = key.code == crossterm::event::KeyCode::Tab;
    // v0.87.1 `getSuggestions` uses the text before the cursor, not the whole
    // buffer (the cursor may be mid-text).
    let text = {
        let value = model.input.value();
        let cursor = model.input.cursor_pos().min(value.len());
        value[..cursor].to_string()
    };
    let Some((trigger, prefix, query, command, debounce_ms)) = completion_context(&text, force)
    else {
        if model.completer.visible {
            model.completer.deactivate();
        }
        return None;
    };

    // 命令参数状态变化：命令不存在或没注册参数补全 → 不弹（对齐 TS 返回 null）。
    if trigger == CompletionTrigger::Argument {
        let has = command
            .as_ref()
            .and_then(|name| model.completer.commands.iter().find(|c| c.name == *name))
            .is_some_and(|c| c.argument_completions.is_some());
        if !has {
            if model.completer.visible {
                model.completer.deactivate();
            }
            return None;
        }
    }

    // 同状态（如方向键/无变化）不重复请求。
    if model.completer.visible
        && model.completer.trigger == Some(trigger)
        && model.completer.prefix == prefix
    {
        return None;
    }

    // Slash 命令候选在内存里，同步算出并回填——避免输入速度快于异步结果
    // 时 Enter 应用到过期选中项（TS 侧 debounce 为 0 且 fuzzy 同步，行为
    // 等价；这里直接同步更稳）。
    if trigger == CompletionTrigger::Slash {
        let items = slash_completion_items(&model.completer.commands, &query);
        if items.is_empty() {
            if model.completer.visible {
                model.completer.deactivate();
            }
            return None;
        }
        model.completer.begin(trigger, &prefix, &query);
        let seq = model.completer.request_seq;
        model.completer.apply_results(seq, items);
        return None;
    }

    model.completer.begin(trigger, &prefix, &query);
    let seq = model.completer.request_seq;
    Some(Cmd::RequestCompletion(CompletionRequest {
        seq,
        trigger,
        prefix,
        query,
        command,
        debounce_ms,
        force,
    }))
}

/// slash 命令候选：fuzzy 过滤（对齐 TS `fuzzyFilter` on command name），
/// 展示 label = name、描述 = hint — desc（对齐 TS `autocomplete.ts`）。
fn slash_completion_items(commands: &[CompletionCommand], query: &str) -> Vec<CompletionItem> {
    // A skill command is ranked by its bare name: typing `idea` should surface
    // `skill:research-idea`, not `skill:deep-research` — the prefix is Pi's, not
    // the user's (TS #9120). Queries that already spell the prefix keep
    // matching it.
    let query_is_skill_prefix = query.trim_start().starts_with("skill:");
    let idx = crate::fuzzy::fuzzy_filter_indices(commands, query, |c| {
        if query_is_skill_prefix {
            c.name.clone()
        } else {
            c.name
                .strip_prefix("skill:")
                .unwrap_or(c.name.as_str())
                .to_string()
        }
    });
    idx.into_iter()
        .map(|(i, _)| {
            let c = &commands[i];
            CompletionItem::new(c.name.clone(), c.display_label(), c.display_description())
        })
        .collect()
}

// ============================================================================
// View — TS interactive layout: transcript / status / editor / footer
// ============================================================================

pub fn view(model: &mut Model, frame: &mut Frame) {
    let area = frame.area();
    let t = model.theme.clone();
    model.scroll_to_end_rect = None;
    // ratatui 0.29 的 `Terminal` 每帧不重置当前 buffer：diff 渲染只重绘
    // 变化的 cell，未重绘的 cell 会保留两个帧前写入的内容。正文/工具块/
    // dock 的行高变化或 Span 被裁剪后，被空出的行必须显式清除，否则旧
    // 字符会残留。整屏先 Clear（缓冲写入，diff 仍只输出变化 cell）。
    frame.render_widget(Clear, area);
    if matches!(&model.mode, AppMode::Editor { .. }) {
        let title = if let AppMode::Editor { title, .. } = &model.mode {
            title.clone()
        } else {
            String::new()
        };
        render_fullscreen_editor(model, frame, area, &title, &t);
        capture_screen_lines(model, frame.buffer_mut(), area);
        return;
    }
    // Login dialogs replace the editor (match the original `editorContainer`).
    let secret = matches!(&model.mode, AppMode::Secret { .. });
    let panel_height_opt = match &model.mode {
        AppMode::Panel { panel } => Some(panel_height(panel)),
        _ => None,
    };
    let (pending_h, status_h, editor_h, footer_h) = dock_heights(model, area);
    let editor_h = if secret {
        7u16.min(area.height.max(1))
    } else if let Some(panel_h) = panel_height_opt {
        panel_h.min(area.height.max(1))
    } else {
        editor_h
    };
    let above_h = widget_rows(model, false);
    let below_h = widget_rows(model, true);
    let chunks = Layout::new(
        Direction::Vertical,
        [
            Constraint::Min(1),
            Constraint::Length(above_h),
            Constraint::Length(pending_h),
            Constraint::Length(status_h),
            Constraint::Length(editor_h),
            Constraint::Length(below_h),
            Constraint::Length(footer_h),
        ],
    )
    .split(area);
    render_body(model, frame.buffer_mut(), chunks[0], &t);
    render_widgets(model, frame, chunks[1], &t, false);
    render_pending_messages(model, frame, chunks[2], &t);
    render_status(model, frame, chunks[3], &t);
    if secret {
        render_secret_input(model, frame, chunks[4], &t);
    } else if panel_height_opt.is_some() {
        if let AppMode::Panel { panel } = &model.mode {
            render_panel(panel, &mut model.cursor_pos, frame, chunks[4], &t);
        }
    } else {
        render_input(model, frame, chunks[4], &t);
    }
    render_widgets(model, frame, chunks[5], &t, true);
    render_footer(model, frame, chunks[6], &t);
    if model.dialog.is_some() {
        render_dialog(model, frame, area, &t);
    } else if let AppMode::Select { list, .. } = &model.mode {
        // Overlays center inside the terminal area (alt screen = the
        // whole visible screen).
        let oa_h = (area.height / 2).clamp(1, area.height.max(1));
        let oa_y = (area.height.saturating_sub(oa_h)) / 2;
        let oa = Rect::new(area.width / 4, oa_y, area.width / 2, oa_h);
        frame.render_widget(Clear, oa);
        list.render_to_frame(frame, oa, &t);
    }
    // Selection highlight last (TS `applySelection` runs after overlays) and
    // then snapshot the screen text for `SelSpace::Screen` selections.
    apply_selection_highlight(model, frame.buffer_mut(), area);
    capture_screen_lines(model, frame.buffer_mut(), area);
}

/// Invert the selected cells (TS `applySelectionHighlight`, `\x1b[7m`).
fn apply_selection_highlight(model: &Model, buf: &mut Buffer, area: Rect) {
    let Some((start, end)) = model.selection.bounds() else {
        return;
    };
    if start.space != end.space {
        return;
    }
    for source_row in start.row..=end.row {
        let line = model
            .selection
            .source_lines
            .get(source_row)
            .map(String::as_str)
            .unwrap_or("");
        let (start_col, end_col) = match start.space {
            SelSpace::Content => {
                columns_for_row(line, source_row, (start, end), 0, model.body_area.width)
            }
            SelSpace::Screen => columns_for_row(line, source_row, (start, end), 0, area.width),
        };
        if end_col <= start_col {
            continue;
        }
        let (base_x, screen_row) = match start.space {
            SelSpace::Content => {
                let y = model.body_area.top() as i32 + source_row as i32 - model.body_scroll as i32;
                if y < model.body_area.top() as i32 || y >= model.body_area.bottom() as i32 {
                    continue;
                }
                (model.body_area.left(), y as u16)
            }
            SelSpace::Screen => (0u16, source_row as u16),
        };
        if screen_row >= area.height {
            continue;
        }
        for col in start_col..end_col {
            let x = base_x + col;
            if x >= area.width {
                break;
            }
            buf[(x, screen_row)].modifier.insert(Modifier::REVERSED);
        }
    }
}

/// Snapshot the rendered screen as plain text lines — the source for
/// `SelSpace::Screen` selections (TS `previousScreen`).
fn capture_screen_lines(model: &mut Model, buf: &Buffer, area: Rect) {
    let height = area.height as usize;
    if model.screen_lines.len() != height {
        model.screen_lines.resize_with(height, String::new);
    }
    for (row, line) in model.screen_lines.iter_mut().enumerate() {
        line.clear();
        write_buffer_row_text(buf, area.x, area.y + row as u16, area.width, line);
    }
}

/// Dock heights (status / editor / footer), TS-style: the status area is
/// always two rows (blank + spinner line while busy), the editor grows with
/// the input up to `max(5, 30% of height)` content rows plus its two
/// borders, the footer is two rows. The transcript keeps at least one row.
/// While the completion menu is open it renders inside the editor (TS
/// SelectList), so the editor grows by the menu rows too.
fn dock_heights(model: &Model, area: Rect) -> (u16, u16, u16, u16) {
    let pending_h = pending_rows(model);
    let status_h = 2u16;
    let footer_h = 2u16;

    let content = input_layout_rows(&model.input, editor_layout_width(area.width))
        .0
        .len() as u16;
    // The editor grows to `max(5, 30% of terminal rows)` — the TS editor
    // measures the screen (in alt-screen mode the frame is the screen).
    let rows = area.height.max(1);
    let max_visible = EDITOR_MIN_ROWS.max(rows * 30 / 100);
    let visible = content.clamp(1, max_visible);
    let completion = completer_rows(&model.completer);
    let editor_h = 1 + visible + completion + 1;
    let available = area.height.saturating_sub(1).saturating_sub(
        status_h + footer_h + pending_h + widget_rows(model, true) + widget_rows(model, false),
    );
    let editor_h = editor_h.min(available.max(3));
    (pending_h, status_h, editor_h.max(3), footer_h)
}

/// Rows the extension widgets occupy on one side of the editor.
fn widget_rows(model: &Model, below: bool) -> u16 {
    model
        .widgets
        .iter()
        .filter(|w| w.below_editor == below)
        .map(|w| w.lines.len() as u16)
        .sum()
}

/// `ui.setWidget` lines: muted text, one row per line (TS renders them as
/// plain `Text` blocks in the editor container).
fn render_widgets(model: &Model, frame: &mut Frame, area: Rect, t: &Theme, below: bool) {
    if area.height == 0 {
        return;
    }
    let style = Style::new().fg(t.muted);
    let mut y = area.y;
    for widget in model.widgets.iter().filter(|w| w.below_editor == below) {
        for line in &widget.lines {
            if y >= area.y + area.height {
                return;
            }
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(line.clone(), style))),
                Rect::new(area.x, y, area.width, 1),
            );
            y += 1;
        }
    }
}

/// Rows for the queued-messages area (TS `pendingMessagesContainer`: the
/// first dock slot above the status line). Each entry renders as one
/// truncated dim line; a spacer row leads and the dequeue hint trails.
/// Zero height when nothing is queued (TS `minSize: 0`).
fn pending_rows(model: &Model) -> u16 {
    let n =
        model.pending_steering.len() + model.pending_follow_up.len() + model.compaction_queue.len();
    if n == 0 {
        0
    } else {
        (1 + n + 1) as u16
    }
}

/// TS `updatePendingMessagesDisplay`: dim `Steering: …` / `Follow-up: …`
/// lines (session queues first, then the compaction queue split by mode,
/// matching `getAllQueuedMessages` order) + the `↳ alt+up` dequeue hint.
fn render_pending_messages(model: &Model, frame: &mut Frame, area: Rect, t: &Theme) {
    if area.height == 0 {
        return;
    }
    let dim = Style::new().fg(t.dim);
    // Leading spacer row (TS `new Spacer(1)` before the first entry).
    if area.height > 1 {
        frame.render_widget(
            Paragraph::new(Line::raw("")),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    let mut y = area.y + 1;
    let put = |y: &mut u16, text: String, frame: &mut Frame| {
        if *y >= area.y + area.height.saturating_sub(1) {
            return;
        }
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, dim))),
            Rect::new(area.x, *y, area.width, 1),
        );
        *y += 1;
    };
    for msg in &model.pending_steering {
        put(&mut y, format!("Steering: {msg}"), frame);
    }
    for (msg, follow_up) in &model.compaction_queue {
        if !*follow_up {
            put(&mut y, format!("Steering: {msg}"), frame);
        }
    }
    for msg in &model.pending_follow_up {
        put(&mut y, format!("Follow-up: {msg}"), frame);
    }
    for (msg, follow_up) in &model.compaction_queue {
        if *follow_up {
            put(&mut y, format!("Follow-up: {msg}"), frame);
        }
    }
    put(
        &mut y,
        "↳ alt+up to edit all queued messages".to_string(),
        frame,
    );
}

/// Rows the completion menu occupies inside the editor (TS SelectList:
/// up to 5 items, plus a `(n/m)` scroll row, or the no-match row).
fn completer_rows(completer: &Completer) -> u16 {
    if !completer.visible {
        return 0;
    }
    if completer.results.is_empty() {
        return 1; // "No matching commands"
    }
    let total = completer.results.len();
    let shown = total.min(5);
    let scroll = if total > 5 { 1 } else { 0 };
    (shown + scroll) as u16
}

fn editor_layout_width(area_width: u16) -> usize {
    (area_width.saturating_sub(1) as usize).max(1)
}

// ============================================================================
// Status area — spinner + "Working..." (TS statusContainer / Loader)
// ============================================================================

fn render_status(model: &Model, frame: &mut Frame, area: Rect, t: &Theme) {
    if area.height == 0 {
        return;
    }
    let busy = model.is_streaming
        || model.is_compacting
        || model.retry_status.is_some()
        || model
            .active_tools
            .iter()
            .any(|t| matches!(t.state, ToolCallState::Running | ToolCallState::Pending));
    // Row 0 is a blank spacer row (TS Loader renders `["", spinner line]`).
    if area.height > 1 {
        let line = if let Some(retry) = &model.retry_status {
            // TS RetryStatusIndicator + CountdownTimer：warning 色 spinner +
            // 逐秒递减的 `Retrying (n/m) in Xs... (esc to cancel)`。
            let elapsed = retry.started_at.elapsed().as_millis() as u64;
            let remaining = retry.delay_ms.saturating_sub(elapsed).div_ceil(1000);
            let label = format!(
                "Retrying ({}/{}) in {}s... (esc to cancel)",
                retry.attempt, retry.max_attempts, remaining
            );
            let ch = SPINNER[(model.tick / 3) as usize % SPINNER.len()];
            Line::from(vec![
                Span::styled(format!("{ch} "), Style::new().fg(t.warning)),
                Span::styled(label, Style::new().fg(t.muted)),
            ])
        } else if model.is_compacting {
            // TS CompactionStatusIndicator: manual / overflow / auto labels
            // with the interrupt hint.
            let label = if model.compaction_manual {
                "Compacting context... (esc to cancel)".to_string()
            } else if model.compaction_overflow {
                "Context overflow detected, Auto-compacting... (esc to cancel)".to_string()
            } else {
                "Auto-compacting... (esc to cancel)".to_string()
            };
            let ch = SPINNER[(model.tick / 3) as usize % SPINNER.len()];
            Line::from(vec![
                Span::styled(format!("{ch} "), Style::new().fg(t.accent)),
                Span::styled(label, Style::new().fg(t.muted)),
            ])
        } else if busy && model.working_visible {
            let ch = SPINNER[(model.tick / 3) as usize % SPINNER.len()];
            let label = model
                .working_message
                .clone()
                .unwrap_or_else(|| "Working...".to_string());
            Line::from(vec![
                Span::styled(format!("{ch} "), Style::new().fg(t.accent)),
                Span::styled(label, Style::new().fg(t.muted)),
            ])
        } else {
            Line::raw("")
        };
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
    }
}

// ============================================================================
// Body — transcript with TS-style message boxes
// ============================================================================

/// Cache key for one tool block's derived layout. A cached entry is reused
/// only while the tool revision, wrap width, expansion mode, cwd and theme
/// name all match (all inputs that can change the wrapped height/preview).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolLayoutKey {
    revision: u64,
    wrap_w: usize,
    expanded: bool,
    cwd: String,
    theme_name: &'static str,
}

/// Pre-wrapped bash output rows for the current expansion mode.
#[derive(Debug)]
struct BashLayout {
    /// Rows to render: the tail 5 when collapsed, all rows when expanded.
    rows: Arc<Vec<String>>,
    skipped: usize,
    empty: bool,
}

/// Cached derived layout of one tool block (computed once per change instead
/// of re-wrapping every tool output on every frame).
#[derive(Debug)]
struct ToolLayoutData {
    height: u16,
    bash: Option<BashLayout>,
}

/// One transcript block (message or tool call). Built by [`render_body`]
/// and consumed by the flat layout + render loop (no folding — TS
/// original renders every block in full).
struct BlockView {
    role: &'static str,
    md_lines: Arc<Vec<Line<'static>>>,
    /// Plain text lines for system notices (rendered muted, no markdown).
    plain_lines: Vec<String>,
    /// Stable block id for tool rows (cache lookup).
    tool_id: u64,
    /// Tool mutation revision at build time (cache key).
    tool_revision: u64,
    tool_name: String,
    tool_args: String,
    /// Session cwd — the read/grep/edit renderers display paths shortened
    /// against it (TS `shortenPath`).
    cwd: String,
    tool_state: Option<ToolCallState>,
    tool_output: String,
    tool_truncation: Option<ToolTruncation>,
    /// Execution timer (TS bash renderer startedAt/endedAt).
    tool_started_at: Option<std::time::Instant>,
    tool_ended_at: Option<std::time::Instant>,
    /// Assistant thinking content (TS `thinking` blocks) — rendered in
    /// `thinkingText` italic below the text.
    thinking_lines: Arc<Vec<Line<'static>>>,
    /// Terminal stop reason of an assistant message (TS post-content
    /// notices: truncated/aborted/error).
    stop_reason: Option<StopReason>,
    error_message: Option<String>,
    /// 扩展自定义渲染（已按当前宽度/展开态渲染好；`Some` 时走
    /// [`ToolRenderer::Custom`]）。
    custom: Option<CustomToolLines>,
    /// Cached derived layout for tool rows (height / wrapped bash preview).
    tool_layout: Option<Arc<ToolLayoutData>>,
}

/// Startup header lines (TS `builtInHeader` ExpandableText): the logo
/// and one-line keybinding hints (compact) or the full list (expanded).
/// Key names are dim, descriptions muted — the same split the TS
/// `keyHint` helper produces.
fn header_lines(expanded: bool, t: &Theme) -> Vec<Line<'static>> {
    let hint = |key: &str, desc: &str| {
        Line::from(vec![
            Span::styled(key.to_string(), Style::new().fg(t.dim)),
            Span::styled(format!(" {desc}"), Style::new().fg(t.muted)),
        ])
    };
    let logo = Line::from(vec![
        Span::styled("Pi", Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(" v{}", env!("CARGO_PKG_VERSION")),
            Style::new().fg(t.dim),
        ),
    ]);
    if !expanded {
        let compact = Line::from(vec![
            Span::styled("escape", Style::new().fg(t.dim)),
            Span::styled(" interrupt", Style::new().fg(t.muted)),
            Span::styled(" · ", Style::new().fg(t.muted)),
            Span::styled("ctrl+c", Style::new().fg(t.dim)),
            Span::styled(" clear", Style::new().fg(t.muted)),
            Span::styled(" · ", Style::new().fg(t.muted)),
            Span::styled("/", Style::new().fg(t.dim)),
            Span::styled(" commands", Style::new().fg(t.muted)),
            Span::styled(" · ", Style::new().fg(t.muted)),
            Span::styled("!", Style::new().fg(t.dim)),
            Span::styled(" bash", Style::new().fg(t.muted)),
            Span::styled(" · ", Style::new().fg(t.muted)),
            Span::styled("ctrl+o", Style::new().fg(t.dim)),
            Span::styled(" more", Style::new().fg(t.muted)),
        ]);
        let press = Line::from(Span::styled(
            "Press ctrl+o to show full startup help and loaded resources.",
            Style::new().fg(t.dim),
        ));
        return vec![logo, compact, press];
    }
    vec![
        logo,
        hint("escape", "to interrupt"),
        hint("ctrl+c", "to clear"),
        hint("ctrl+c twice", "to exit"),
        hint("ctrl+z", "to suspend"),
        hint("ctrl+k", "to delete to end"),
        hint("shift+tab", "to cycle thinking level"),
        hint("ctrl+p/shift+ctrl+p", "to cycle models"),
        hint("ctrl+l", "to select model"),
        hint("ctrl+o", "to expand tools"),
        hint("ctrl+t", "to expand thinking"),
        hint("ctrl+g", "for external editor"),
        hint("/", "for commands"),
        hint("!", "to run bash"),
        hint("!!", "to run bash (no context)"),
        hint("alt+enter", "to queue follow-up"),
        hint("alt+up", "to edit all queued messages"),
        hint("ctrl+v", "to paste image (with text fallback)"),
        hint("drop files", "to attach"),
    ]
}

/// 把扩展的自定义渲染输出解析成终端行（标题粗体、次要行/脚注 dim、
/// 正文按需走 Markdown）。
fn custom_tool_lines(rendered: ToolCustomRender, wrap_w: usize, t: &Theme) -> CustomToolLines {
    // 标题行：所有段拼成一行，统一加粗（TS `theme.bold(...)`）。
    let title: Vec<Line<'static>> = if rendered.title.is_empty() {
        Vec::new()
    } else {
        vec![Line::from(
            rendered
                .title
                .iter()
                .map(|span| custom_span(span, t, true))
                .collect::<Vec<_>>(),
        )]
    };

    let mut blocks: Vec<CustomRenderedBlock> = Vec::new();
    for block in rendered.blocks {
        match block {
            CustomBlock::Spacer => blocks.push(CustomRenderedBlock::Spacer),
            CustomBlock::Line(spans) => {
                blocks.push(CustomRenderedBlock::Lines(vec![Line::from(
                    spans
                        .iter()
                        .map(|span| custom_span(span, t, false))
                        .collect::<Vec<_>>(),
                )]));
            }
            CustomBlock::Markdown(text) => {
                if text.is_empty() {
                    continue;
                }
                let mut md = Markdown::with_theme(&text, wrap_w, t);
                blocks.push(CustomRenderedBlock::Lines(md.render(wrap_w).to_vec()));
            }
        }
    }
    CustomToolLines { title, blocks }
}

/// 一个语义 span → ratatui `Span`（颜色按当前主题解析）。
fn custom_span(span: &CustomSpan, t: &Theme, bold: bool) -> Span<'static> {
    let mut style = match span.style {
        CustomTextStyle::Default => Style::new().fg(t.tool_output),
        CustomTextStyle::Muted => Style::new().fg(t.muted),
        CustomTextStyle::Dim => Style::new().fg(t.dim),
        CustomTextStyle::Accent => Style::new().fg(t.accent),
        CustomTextStyle::Warning => Style::new().fg(t.warning),
        CustomTextStyle::Error => Style::new().fg(t.error),
        CustomTextStyle::Success => Style::new().fg(t.success),
        CustomTextStyle::Bold => Style::new().fg(t.tool_title),
    };
    if bold || matches!(span.style, CustomTextStyle::Bold) {
        style = style.add_modifier(Modifier::BOLD);
    }
    Span::styled(span.text.clone(), style)
}

/// Build the transcript blocks in TS chatContainer order: header first,
/// then messages and tool calls interleaved by their shared block-id
/// sequence (a tool call sits right after the assistant message that
/// requested it).
fn build_blocks(model: &mut Model, wrap_w: usize, t: &Theme) -> Vec<BlockView> {
    let mut blocks: Vec<BlockView> = Vec::new();
    // Startup header first (TS documentContainer: headerContainer above
    // chatContainer — it scrolls away as content grows).
    if model.show_header {
        blocks.push(BlockView {
            role: "header",
            md_lines: Arc::new(header_lines(model.tool_output_expanded, t)),
            plain_lines: Vec::new(),
            tool_id: 0,
            tool_revision: 0,
            tool_name: String::new(),
            tool_args: String::new(),
            cwd: String::new(),
            tool_state: None,
            tool_output: String::new(),
            tool_truncation: None,
            tool_started_at: None,
            tool_ended_at: None,
            thinking_lines: Arc::new(Vec::new()),
            stop_reason: None,
            error_message: None,
            custom: None,
            tool_layout: None,
        });
    }
    // Tools and messages share one block-id sequence (allocated in event
    // order), so sorting by id reproduces the TS chatContainer ordering.
    let mut pending: Vec<(u64, BlockView)> = Vec::new();
    let expanded = model.tool_output_expanded;
    for tool in &model.active_tools {
        // 扩展自定义渲染（TS renderCall/renderResult）：每帧按当前宽度和
        // 展开态重建，和 TS 组件树在 layout 时求值等价。
        let custom = model.custom_tool_render.as_ref().and_then(|render| {
            let input = CustomToolRenderInput {
                name: &tool.name,
                cwd: &model.cwd,
                expanded,
                args: &tool.args,
                output: &tool.output,
                details: tool.details.as_ref(),
                is_error: matches!(tool.state, ToolCallState::Failed),
            };
            render(&input).map(|rendered| custom_tool_lines(rendered, wrap_w, t))
        });
        pending.push((
            tool.id,
            BlockView {
                role: "tool",
                md_lines: Arc::new(Vec::new()),
                plain_lines: Vec::new(),
                tool_id: tool.id,
                tool_revision: tool.revision,
                tool_name: tool.name.clone(),
                tool_args: tool.args.clone(),
                cwd: model.cwd.clone(),
                tool_state: Some(tool.state.clone()),
                tool_output: tool.output.clone(),
                tool_truncation: tool.truncation.clone(),
                tool_started_at: tool.started_at,
                tool_ended_at: tool.ended_at,
                thinking_lines: Arc::new(Vec::new()),
                stop_reason: None,
                error_message: None,
                custom,
                tool_layout: None,
            },
        ));
    }
    for msg in &mut model.messages {
        let lines = msg.md.render_shared(wrap_w);
        let role = if msg.role == "user" {
            "user"
        } else if msg.role == "system" {
            "system"
        } else {
            "assistant"
        };
        let thinking_lines = if role == "assistant" && !msg.thinking.is_empty() {
            if model.hide_thinking {
                // TS `AssistantMessageComponent.setHideThinkingBlock`:
                // collapsed blocks render the italic thinkingText label.
                Arc::new(vec![Line::from("Thinking...")])
            } else {
                msg.thinking_md.render_shared(wrap_w)
            }
        } else {
            Arc::new(Vec::new())
        };
        pending.push((
            msg.id,
            BlockView {
                role,
                md_lines: lines,
                plain_lines: if msg.role == "system" {
                    msg.text.lines().map(str::to_string).collect()
                } else {
                    Vec::new()
                },
                tool_id: 0,
                tool_revision: 0,
                tool_name: String::new(),
                tool_args: String::new(),
                cwd: String::new(),
                tool_state: None,
                tool_output: String::new(),
                tool_truncation: None,
                tool_started_at: None,
                tool_ended_at: None,
                thinking_lines,
                stop_reason: msg.stop_reason,
                error_message: msg.error_message.clone(),
                custom: None,
                tool_layout: None,
            },
        ));
    }
    pending.sort_by_key(|(id, _)| *id);
    blocks.extend(pending.into_iter().map(|(_, b)| b));
    blocks
}

/// Inter-block blank rows, mirroring the TS `addMessageToChat` spacers.
///
/// Returns `(gaps, leads)`:
/// - `gaps[i]`: a trailing blank after each non-assistant block. TS boxes
///   (user / tool) are followed by the assistant response, which itself
///   opens with an internal `Spacer(1)` when it has visible content.
/// - `leads[i]`: a leading blank before a user block that directly follows
///   an assistant block. TS inserts `new Spacer(1)` *before* a user message
///   whenever the chat already has content — i.e. a blank line at the turn
///   boundary (end of the previous assistant message -> start of the next
///   user message). Without it, consecutive turns render back to back with
///   no separation, unlike the TS original.
fn block_gaps(blocks: &[BlockView]) -> (Vec<u16>, Vec<u16>) {
    let gaps: Vec<u16> = blocks
        .iter()
        .map(|b| if b.role == "assistant" { 0 } else { 1 })
        .collect();
    let leads: Vec<u16> = std::iter::once(0)
        .chain(blocks.windows(2).map(|w| {
            if w[1].role == "user" && w[0].role == "assistant" {
                1
            } else {
                0
            }
        }))
        .collect();
    (gaps, leads)
}

/// Cache key for a tool row under the current layout parameters.
fn tool_layout_key(model: &Model, b: &BlockView, expanded: bool, wrap_w: usize) -> ToolLayoutKey {
    ToolLayoutKey {
        revision: b.tool_revision,
        wrap_w,
        expanded,
        cwd: b.cwd.clone(),
        theme_name: model.theme.name,
    }
}

/// Compute one tool block's derived layout (height + wrapped bash rows).
fn compute_tool_layout(b: &BlockView, expanded: bool, wrap_w: usize, t: &Theme) -> ToolLayoutData {
    if tool_renderer(b) == ToolRenderer::Bash {
        let visual = visual_lines(&bash_display_text(b), wrap_w);
        let empty = visual.is_empty();
        let (shown, skipped) = if expanded || visual.len() <= BASH_PREVIEW_LINES {
            (visual.len(), 0)
        } else {
            (
                BASH_PREVIEW_LINES,
                visual.len().saturating_sub(BASH_PREVIEW_LINES),
            )
        };
        let start = visual.len().saturating_sub(shown);
        let rows: Vec<String> = visual.into_iter().skip(start).collect();
        let warns = bash_warning_rows(b);
        let out_rows = if empty {
            0
        } else {
            1 + u16::from(skipped > 0) + shown as u16
        };
        let height = BOX_PAD_Y
            + title_rows(&bash_title_line(b, t), wrap_w)
            + out_rows
            + warns
            + 1
            + 1
            + BOX_PAD_Y;
        ToolLayoutData {
            height,
            bash: Some(BashLayout {
                rows: Arc::new(rows),
                skipped,
                empty,
            }),
        }
    } else {
        ToolLayoutData {
            height: block_height(b, expanded, wrap_w, t),
            bash: None,
        }
    }
}

/// Height of one block, using the per-tool derived layout cache for tool
/// rows. Custom-rendered rows are re-evaluated every frame (their callback
/// result may depend on host state) and bypass the cache.
fn block_height_cached(
    model: &mut Model,
    b: &mut BlockView,
    expanded: bool,
    wrap_w: usize,
    t: &Theme,
) -> u16 {
    if b.role != "tool" {
        return block_height(b, expanded, wrap_w, t);
    }
    if let Some(layout) = b.tool_layout.as_ref() {
        return layout.height;
    }
    if b.custom.is_some() {
        return block_height(b, expanded, wrap_w, t);
    }
    let key = tool_layout_key(model, b, expanded, wrap_w);
    if let Some((cached_key, data)) = model.tool_layout_cache.get(&b.tool_id) {
        if *cached_key == key {
            let data = Arc::clone(data);
            let height = data.height;
            b.tool_layout = Some(data);
            return height;
        }
    }
    let data = Arc::new(compute_tool_layout(b, expanded, wrap_w, t));
    let height = data.height;
    model
        .tool_layout_cache
        .insert(b.tool_id, (key, Arc::clone(&data)));
    b.tool_layout = Some(data);
    height
}

/// Resolve heights for every block, filling the tool layout cache as needed.
fn block_heights_cached(
    model: &mut Model,
    blocks: &mut [BlockView],
    expanded: bool,
    wrap_w: usize,
    t: &Theme,
) -> Vec<u16> {
    let mut heights = Vec::with_capacity(blocks.len());
    for b in blocks.iter_mut() {
        heights.push(block_height_cached(model, b, expanded, wrap_w, t));
    }
    heights
}

fn render_body(model: &mut Model, frame: &mut Buffer, area: Rect, t: &Theme) {
    let wrap_w = (area.width as usize)
        .saturating_sub((BOX_PAD_X * 2 + 2) as usize)
        .max(10);
    let mut blocks = build_blocks(model, wrap_w, t);
    let expanded = model.tool_output_expanded;
    let heights = block_heights_cached(model, &mut blocks, expanded, wrap_w, t);
    let (gaps, leads) = block_gaps(&blocks);

    // TS ScrollView semantics: `scroll_offset` is the viewport-top offset in
    // content rows. Row renderers clip to `area`, so off-screen rows are skipped
    // automatically (internal scrollback: the transcript lives in the model).
    let total_h: u16 = heights
        .iter()
        .zip(&gaps)
        .zip(&leads)
        .map(|((h, g), l)| h + g + l)
        .sum();
    let max_scroll = (total_h as usize).saturating_sub(area.height as usize);
    // Clamp + overscroll re-engage (grok `follow_by_overscroll`): a scroll-down
    // that lands at the bottom re-enables follow. Follow mirrors viewport position
    // (TS ScrollView keeps scrollTop == maxScrollTop while following).
    let scroll = if model.auto_scroll {
        model.scroll_offset = max_scroll;
        max_scroll
    } else {
        let clamped = model.scroll_offset.min(max_scroll);
        if model.scroll_offset >= max_scroll {
            model.auto_scroll = true;
        }
        clamped
    };
    // Selection projection metadata: mouse selection works in content-row
    // coordinates (TS `SelectionPoint.scrollView`), so the render records the
    // body rect / scroll offset used by `apply_selection_highlight` and the
    // mouse handlers.
    model.body_area = area;
    model.body_scroll = scroll;
    model.body_max_scroll = max_scroll;
    model.content_height = total_h as usize;
    render_blocks(
        frame,
        area,
        t,
        &blocks,
        &heights,
        &gaps,
        &leads,
        area.top() as i32 - scroll as i32,
        expanded,
        wrap_w,
    );

    if blocks.is_empty() {
        // 空转录提示行。view() 开头已整屏 Clear，这里无需再擦除。
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No messages yet. Type and press Enter.",
                Style::new().fg(t.muted),
            ))),
            Rect::new(
                area.x + BOX_PAD_X,
                area.y + 1,
                area.width.saturating_sub(2),
                1,
            ),
        );
    }

    // TS `compositeScrollToEndIndicator`: while scrolled away from the end,
    // overlay a centered jump-to-latest label on the transcript's last row.
    if !model.auto_scroll && max_scroll > 0 {
        render_scroll_to_end_indicator(model, frame, area, t);
    }
}

/// Label shown at the bottom of the transcript while scrolled away from the
/// latest content (TS `tui-renderer.ts` `scrollToEndIndicator`).
const SCROLL_TO_END_LABEL: &str = " ↓ Jump to latest message · End ";

/// Draw the jump-to-latest indicator centered on the transcript's last row
/// and record its hit rect for mouse clicks (TS `compositeScrollToEndIndicator`).
fn render_scroll_to_end_indicator(model: &mut Model, buf: &mut Buffer, area: Rect, t: &Theme) {
    if area.width == 0 || area.height == 0 {
        model.scroll_to_end_rect = None;
        return;
    }
    let row = area.y + area.height - 1;
    // TS: truncate to the clip width first, then center the visible label.
    let label = truncate_to_width_suffix(SCROLL_TO_END_LABEL, area.width as usize, "");
    let label_width = visible_width(&label);
    if label_width == 0 {
        model.scroll_to_end_rect = None;
        return;
    }
    let column = area.x + ((area.width as usize).saturating_sub(label_width) / 2) as u16;
    // No scrollbar in pi-tui: the available width runs to the clip's right edge.
    let available = area.right().saturating_sub(column) as usize;
    let text = truncate_to_width_suffix(&label, available, "");
    let text_width = visible_width(&text);
    if text_width == 0 {
        model.scroll_to_end_rect = None;
        return;
    }
    let style = Style::new().bg(t.selected_bg).fg(t.text);
    let rect = Rect::new(column, row, text_width as u16, 1);
    Paragraph::new(Line::from(Span::styled(text, style))).render(rect, buf);
    model.scroll_to_end_rect = Some(rect);
}

/// Render the transcript blocks top-down starting at `start_y` (content row
/// coordinates for the off-screen content buffer, or `body.top - scroll` for
/// the visible frame). Shared by [`render_body`] and
/// [`transcript_content_lines`] so display and copy use one code path.
#[allow(clippy::too_many_arguments)]
fn render_blocks(
    frame: &mut Buffer,
    area: Rect,
    t: &Theme,
    blocks: &[BlockView],
    heights: &[u16],
    gaps: &[u16],
    leads: &[u16],
    start_y: i32,
    expanded: bool,
    wrap_w: usize,
) {
    let area_top = area.top() as i32;
    let area_bottom = area.bottom() as i32;
    let mut ly = start_y;
    for (idx, item) in blocks.iter().enumerate() {
        let h = (heights[idx] + gaps[idx] + leads[idx]) as i32;
        if h <= 0 {
            continue;
        }
        // Render at the block's top offset by its leading gap (the TS blank
        // at the assistant->user turn boundary).
        let render_y = ly + leads[idx] as i32;
        let block_bottom = render_y + heights[idx] as i32;
        // Off-screen blocks are skipped entirely: while scrolled up, the
        // streaming tail (and big tool outputs) cost no wrapping or span
        // construction at all.
        if block_bottom > area_top && render_y < area_bottom {
            match item.role {
                "tool" => _ = render_tool_block(frame, area, item, expanded, t, render_y, wrap_w),
                "user" => _ = render_user_block(frame, area, item, t, render_y),
                "system" => _ = render_system_block(frame, area, item, t, render_y),
                "header" => _ = render_header_block(frame, area, item, render_y),
                _ => _ = render_assistant_block(frame, area, item, t, render_y),
            }
        }
        ly += h;
    }
}

/// Plain-text content rows of the transcript (selection source for content-row
/// selections). Renders the full document into an off-screen buffer of the
/// content height — the equivalent of the TS `scrollContentLines`.
fn transcript_content_lines(model: &mut Model) -> Vec<String> {
    let area = model.body_area;
    if area.width == 0 {
        return Vec::new();
    }
    let t = model.theme.clone();
    let wrap_w = (area.width as usize)
        .saturating_sub((BOX_PAD_X * 2 + 2) as usize)
        .max(10);
    let expanded = model.tool_output_expanded;
    let mut blocks = build_blocks(model, wrap_w, &t);
    let heights = block_heights_cached(model, &mut blocks, expanded, wrap_w, &t);
    let (gaps, leads) = block_gaps(&blocks);
    let total_h: u16 = heights
        .iter()
        .zip(&gaps)
        .zip(&leads)
        .map(|((h, g), l)| h + g + l)
        .sum::<u16>();
    if total_h > MAX_SELECTION_CONTENT_ROWS {
        return Vec::new();
    }
    let content_h = total_h.max(1);
    let content_area = Rect::new(0, 0, area.width, content_h);
    let mut buf = Buffer::empty(content_area);
    render_blocks(
        &mut buf,
        content_area,
        &t,
        &blocks,
        &heights,
        &gaps,
        &leads,
        0,
        expanded,
        wrap_w,
    );
    (0..content_h)
        .map(|y| buffer_row_text(&buf, 0, y, area.width))
        .collect()
}

/// Concatenate the symbols of one buffer row into plain text.
///
/// Wide characters (CJK, emoji) occupy two cells: the first holds the glyph
/// and the second is a continuation cell that ratatui fills with a space.
/// Emitting it would insert a visible gap after every wide glyph and shift
/// every following column, so the continuation cell is skipped.
fn write_buffer_row_text(buf: &Buffer, x: u16, y: u16, width: u16, out: &mut String) {
    let area = buf.area();
    let mut skip_continuation = false;
    for col in 0..width {
        let cx = x + col;
        if cx >= area.width || y >= area.height {
            break;
        }
        let symbol = buf[(cx, y)].symbol();
        if symbol.is_empty() {
            // Continuation cell marker with no symbol: nothing follows to skip.
            skip_continuation = false;
            continue;
        }
        if skip_continuation {
            // Second cell of the previous wide glyph: drop its filler space.
            skip_continuation = false;
            continue;
        }
        out.push_str(symbol);
        skip_continuation = unicode_width::UnicodeWidthStr::width(symbol) >= 2;
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
}

fn buffer_row_text(buf: &Buffer, x: u16, y: u16, width: u16) -> String {
    let mut out = String::new();
    write_buffer_row_text(buf, x, y, width, &mut out);
    out
}

/// Render one row into the body if it lies inside the body area.
fn render_body_row(frame: &mut Buffer, area: Rect, y: i32, widget: impl ratatui::widgets::Widget) {
    if y >= area.top() as i32 && y < area.bottom() as i32 {
        frame.render_widget(widget, Rect::new(area.x, y as u16, area.width, 1));
    }
}

/// Which TS `renderCall`/`renderResult` applies (`core/tools/{bash,read,
/// grep,edit,write}.ts`); tools without a registered renderer use the
/// generic fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRenderer {
    Bash,
    Read,
    Grep,
    Edit,
    Write,
    /// 扩展提供的自定义渲染（TS `renderCall`/`renderResult`）。
    Custom,
    Fallback,
}

fn tool_renderer(b: &BlockView) -> ToolRenderer {
    // 扩展自定义渲染优先于内置 renderer（TS 里工具自带的 renderCall/
    // renderResult 覆盖 fallback 组件）。
    if b.custom.is_some() {
        return ToolRenderer::Custom;
    }
    match b.tool_name.as_str() {
        "bash" => ToolRenderer::Bash,
        "read" => ToolRenderer::Read,
        "grep" => ToolRenderer::Grep,
        "edit" => ToolRenderer::Edit,
        "write" => ToolRenderer::Write,
        _ => ToolRenderer::Fallback,
    }
}

/// TS `str(value)`: a JSON string is returned as-is, null/undefined become an
/// empty string, and any other type is invalid (`[invalid arg]`).
enum StrArg {
    Invalid,
    Empty,
    Text(String),
}

fn str_arg(value: Option<&serde_json::Value>) -> StrArg {
    match value {
        None => StrArg::Empty,
        Some(v) if v.is_null() => StrArg::Empty,
        Some(v) => match v.as_str() {
            Some(s) => StrArg::Text(s.to_string()),
            None => StrArg::Invalid,
        },
    }
}

/// `file_path ?? path` (the `??` only falls back on null/undefined).
fn file_path_arg(v: &serde_json::Value) -> StrArg {
    let selected = v
        .get("file_path")
        .filter(|p| !p.is_null())
        .or_else(|| v.get("path"));
    str_arg(selected)
}

/// Bash `command` display arg (TS `str()` in render-utils.ts: a non-string
/// value is invalid → `[invalid arg]`, missing/empty → `...`).
enum BashCommandArg {
    /// Non-string `command` value (TS `str()` returns null → `[invalid arg]`).
    Invalid,
    /// String value (possibly empty — TS renders empty/missing as `...`).
    Text(String),
}

/// Extract `command` / `timeout` from the bash args JSON (TS `bashSchema`).
///
/// `timeout` keeps the exact JSON number (fractional seconds allowed) and is
/// `None` when missing or falsy — TS `formatBashCall` uses a truthy check
/// (`timeout ? \` (timeout ${timeout}s)\` : ""`), so `0` renders no suffix
/// and `1.5` renders ` (timeout 1.5s)`.
fn bash_call_args(args: &str) -> (BashCommandArg, Option<f64>) {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or(serde_json::Value::Null);
    let command = match v.get("command") {
        Some(c) if c.is_string() => BashCommandArg::Text(c.as_str().unwrap_or("").to_string()),
        Some(_) => BashCommandArg::Invalid,
        None => BashCommandArg::Text(String::new()),
    };
    let timeout = v
        .get("timeout")
        .and_then(|t| t.as_f64())
        .filter(|t| *t != 0.0 && t.is_finite());
    (command, timeout)
}

/// Visible display width of a text run (CJK wide glyphs count two columns;
/// tabs are already expanded by the caller). Equivalent to TS `visibleWidth`.
fn visible_width(text: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    text.graphemes(true).map(grapheme_width).sum()
}

/// Approximate v0.87.1 `graphemeWidth`: an emoji cluster (emoji base, ZWJ, or
/// variation selector) occupies two cells as a whole, so a ZWJ family is 2
/// rather than the sum of its code points (6). Other clusters sum their
/// code-point widths.
fn grapheme_width(segment: &str) -> usize {
    if segment == "\t" {
        return 3;
    }
    let is_emoji_cluster = segment.chars().any(|c| {
        matches!(
            c as u32,
            0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0x1F1E6..=0x1F1FF
        ) || c == '\u{FE0F}'
            || c == '\u{200D}'
    });
    if is_emoji_cluster {
        return 2;
    }
    segment
        .chars()
        .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Break an over-long token into pieces each fitting `width` columns,
/// never splitting a wide glyph (TS `breakLongWord`).
fn break_long_token(token: &str, width: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut col = 0usize;
    for (idx, ch) in token.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + w > width && col > 0 {
            pieces.push(token[start..idx].to_string());
            start = idx;
            col = 0;
        }
        col += w;
    }
    pieces.push(token[start..].to_string());
    pieces
}

/// Word-wrap tool output into display-width visual lines, mirroring the TS
/// `Text` renderer (`wrapTextWithAnsi` + `truncateToVisualLines`):
///
/// - tabs expand to 3 spaces (TS `Text.render`),
/// - lines break at word boundaries; an over-long token breaks at the
///   column limit (CJK-aware),
/// - every visual line is right-trimmed,
/// - empty input yields no lines (TS `truncateToVisualLines` returns `[]`).
fn visual_lines(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    // v0.87.1 `Text.render` returns no lines when `text.trim() === ""`.
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.replace('\t', "   ");
        if visible_width(&line) <= width {
            out.push(line.trim_end().to_string());
            continue;
        }
        // Tokenize into whitespace / non-whitespace runs (TS
        // `splitIntoTokensWithAnsi` on ANSI-free text).
        let mut tokens: Vec<&str> = Vec::new();
        let mut rest: &str = &line;
        while !rest.is_empty() {
            let is_ws = rest.starts_with(char::is_whitespace);
            let idx = rest
                .find(|c: char| c.is_whitespace() != is_ws)
                .unwrap_or(rest.len());
            tokens.push(&rest[..idx]);
            rest = &rest[idx..];
        }
        let mut current = String::new();
        let mut current_w = 0usize;
        let mut wrapped: Vec<String> = Vec::new();
        for token in tokens {
            let token_w = visible_width(token);
            let is_ws = token.chars().all(|c| c.is_whitespace());
            if token_w > width && !is_ws {
                // Flush the current line, then break the long token; the
                // last piece becomes the current line (TS `breakLongWord`).
                if !current.is_empty() {
                    wrapped.push(current.trim_end().to_string());
                    current.clear();
                }
                let pieces = break_long_token(token, width);
                if let Some((last, rest)) = pieces.split_last() {
                    for p in rest {
                        wrapped.push(p.clone());
                    }
                    current = last.clone();
                    current_w = visible_width(&current);
                }
                continue;
            }
            if current_w + token_w > width && current_w > 0 {
                wrapped.push(current.trim_end().to_string());
                if is_ws {
                    current.clear();
                    current_w = 0;
                } else {
                    current = token.to_string();
                    current_w = token_w;
                }
            } else {
                current.push_str(token);
                current_w += token_w;
            }
        }
        if !current.is_empty() {
            wrapped.push(current.trim_end().to_string());
        }
        out.extend(wrapped);
    }
    out
}

/// First `limit` raw lines of `text`, word-wrapped into display rows, plus
/// the number of raw lines hidden beyond the limit. TS tool renderers
/// (read/grep/fallback) count the preview budget in *raw* lines but the
/// `Text` component word-wraps each one at render width.
fn preview_wrapped(text: &str, wrap_w: usize, limit: usize) -> (Vec<String>, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let shown = total.min(limit);
    let mut rows = Vec::new();
    for line in lines.iter().take(shown) {
        rows.extend(visual_lines(line, wrap_w));
    }
    (rows, total - shown)
}

/// Bash display text: TS `rebuildBashResultRenderComponent` trims the
/// output and strips the model-facing truncation footer
/// (`\n\n[Showing ... Full output: path]`) when the truncation metadata
/// carries the full output path — the warning line is re-rendered from
/// `details` instead of showing the footer twice.
fn bash_display_text(b: &BlockView) -> String {
    let mut output = b.tool_output.trim().to_string();
    if let Some(t) = &b.tool_truncation {
        if t.truncated && t.full_output_path.is_some() && output.ends_with(']') {
            if let Some(footer_start) = output.rfind("\n\n[") {
                let footer = &output[footer_start..];
                let path = t.full_output_path.as_deref().unwrap_or("");
                if footer.contains(path) {
                    output = output[..footer_start].trim_end().to_string();
                }
            }
        }
    }
    output
}

/// Warning rows for the truncation metadata (blank separator + the
/// `[Full output: ...]` / `[Truncated: ...]` line) — TS bash/read
/// renderers append `\n` + warning text before the timer.
fn bash_warning_rows(b: &BlockView) -> u16 {
    match &b.tool_truncation {
        Some(t) if t.truncated || t.full_output_path.is_some() => 2,
        _ => 0,
    }
}

/// The warning line text (TS `warnings.join(". ")` wrapped in brackets).
fn bash_warning_text(b: &BlockView) -> Option<String> {
    let t = b.tool_truncation.as_ref()?;
    if !t.truncated && t.full_output_path.is_none() {
        return None;
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(path) = &t.full_output_path {
        warnings.push(format!("Full output: {path}"));
    }
    if t.truncated {
        if t.truncated_by.as_deref() == Some("lines") {
            warnings.push(format!(
                "Truncated: showing {} of {} lines",
                t.output_lines, t.total_lines
            ));
        } else {
            // TS falls back to DEFAULT_MAX_BYTES when maxBytes is missing.
            let max_bytes = if t.max_bytes != 0 {
                t.max_bytes
            } else {
                DEFAULT_MAX_BYTES
            };
            warnings.push(format!(
                "Truncated: {} lines shown ({} limit)",
                t.output_lines,
                format_size(max_bytes)
            ));
        }
    }
    Some(format!("[{}]", warnings.join(". ")))
}

/// Whether the read block shows its content: TS `formatReadResult` returns
/// "" when collapsed, but always renders when the tool errored.
fn read_content_visible(b: &BlockView, expanded: bool) -> bool {
    (expanded || matches!(b.tool_state, Some(ToolCallState::Failed)))
        && !b.tool_output.trim().is_empty()
}

/// read truncation warnings (TS `formatReadResult`): `[First line exceeds
/// X limit]`, `[Truncated: showing N of M lines (N line limit)]`, or
/// `[Truncated: N lines shown (X limit)]`.
fn read_warning_text(b: &BlockView) -> Option<String> {
    let t = b.tool_truncation.as_ref()?;
    if !t.truncated {
        return None;
    }
    if t.first_line_exceeds_limit {
        let max_bytes = if t.max_bytes != 0 {
            t.max_bytes
        } else {
            DEFAULT_MAX_BYTES
        };
        return Some(format!(
            "[First line exceeds {} limit]",
            format_size(max_bytes)
        ));
    }
    if t.truncated_by.as_deref() == Some("lines") {
        let max_lines = if t.max_lines != 0 {
            t.max_lines
        } else {
            DEFAULT_MAX_LINES
        };
        return Some(format!(
            "[Truncated: showing {} of {} lines ({} line limit)]",
            t.output_lines, t.total_lines, max_lines
        ));
    }
    let max_bytes = if t.max_bytes != 0 {
        t.max_bytes
    } else {
        DEFAULT_MAX_BYTES
    };
    Some(format!(
        "[Truncated: {} lines shown ({} limit)]",
        t.output_lines,
        format_size(max_bytes)
    ))
}

/// grep truncation warnings (TS `formatGrepResult`): `[Truncated: ...]`
/// with the parts joined by ", ".
fn grep_warning_text(b: &BlockView) -> Option<String> {
    let t = b.tool_truncation.as_ref()?;
    let mut warnings: Vec<String> = Vec::new();
    if let Some(ml) = t.match_limit_reached {
        warnings.push(format!("{ml} matches limit"));
    }
    if t.truncated {
        let max_bytes = if t.max_bytes != 0 {
            t.max_bytes
        } else {
            DEFAULT_MAX_BYTES
        };
        warnings.push(format!("{} limit", format_size(max_bytes)));
    }
    if t.lines_truncated == Some(true) {
        warnings.push("some lines truncated".to_string());
    }
    if warnings.is_empty() {
        None
    } else {
        Some(format!("[Truncated: {}]", warnings.join(", ")))
    }
}

/// Bash output preview (TS `BASH_PREVIEW_LINES` = 5): the *tail* visual
/// lines are kept when not expanded; `skipped` counts the hidden leading
/// lines (shown as an `... (N earlier lines, ctrl+o to expand)` hint).
/// The model-facing truncation footer is stripped first (TS
/// `rebuildBashResultRenderComponent`).
fn bash_preview(b: &BlockView, wrap_w: usize, expanded: bool) -> (usize, usize) {
    let visual = visual_lines(&bash_display_text(b), wrap_w);
    if expanded || visual.len() <= BASH_PREVIEW_LINES {
        (visual.len(), 0)
    } else {
        (BASH_PREVIEW_LINES, visual.len() - BASH_PREVIEW_LINES)
    }
}

/// Height of a block. Matches the renderers row for row: user blocks are a
/// `Box(padX=1, padY=1)` (top pad + content + bottom pad), tool blocks the
/// same plus a title row and the (preview-truncated) output, assistant /
/// system blocks are plain lines with no padding. Messages are never
/// truncated — the transcript scrolls (TS ScrollView), and only tool
/// output has the TS preview budget when not expanded.
fn block_height(b: &BlockView, expanded: bool, wrap_w: usize, t: &Theme) -> u16 {
    match b.role {
        "header" => b.md_lines.len() as u16,
        "tool" => {
            match tool_renderer(b) {
                ToolRenderer::Bash => {
                    // bash renderer: title (word-wrapped) + (blank + hint +
                    // tail preview when output non-empty) + warnings + blank +
                    // Elapsed/Took line.
                    let (_shown, skipped) = bash_preview(b, wrap_w, expanded);
                    let hint = if skipped > 0 { 1 } else { 0 };
                    let warns = bash_warning_rows(b);
                    let out_rows = if bash_display_text(b).is_empty() {
                        0
                    } else {
                        1 + hint as u16 + _shown as u16
                    };
                    BOX_PAD_Y
                        + title_rows(&bash_title_line(b, t), wrap_w)
                        + out_rows
                        + warns
                        + 1
                        + 1
                        + BOX_PAD_Y
                }
                ToolRenderer::Read => {
                    // read renderer: title only when collapsed and not an
                    // error (TS `formatReadResult` returns ""); when
                    // visible: blank + up to 10 wrapped raw lines (all of
                    // them when expanded) + more hint + truncation warnings.
                    let content = if read_content_visible(b, expanded) {
                        let limit = if expanded {
                            usize::MAX
                        } else {
                            READ_PREVIEW_LINES
                        };
                        let (rows, remaining) =
                            preview_wrapped(b.tool_output.trim_end(), wrap_w, limit);
                        let more = if remaining > 0 { 1 } else { 0 };
                        let warns = if read_warning_text(b).is_some() { 2 } else { 0 };
                        1 + rows.len() as u16 + more + warns
                    } else {
                        0
                    };
                    BOX_PAD_Y + title_rows(&read_title_line(b, t), wrap_w) + content + BOX_PAD_Y
                }
                ToolRenderer::Grep => {
                    // grep renderer: title + (blank + up to 15 wrapped raw
                    // lines + hint + warnings when output non-empty).
                    let mut content = 0u16;
                    if !b.tool_output.trim().is_empty() {
                        let limit = if expanded { usize::MAX } else { 15 };
                        let (rows, remaining) =
                            preview_wrapped(b.tool_output.trim(), wrap_w, limit);
                        let more = if remaining > 0 { 1 } else { 0 };
                        let warns = if grep_warning_text(b).is_some() { 2 } else { 0 };
                        content = 1 + rows.len() as u16 + more + warns;
                    }
                    BOX_PAD_Y + title_rows(&grep_title_line(b, t), wrap_w) + content + BOX_PAD_Y
                }
                ToolRenderer::Edit => {
                    // edit renderer: title + blank + diff text.
                    let total = b.tool_output.lines().count();
                    BOX_PAD_Y
                        + title_rows(&edit_title_line(b, t), wrap_w)
                        + 1
                        + total as u16
                        + BOX_PAD_Y
                }
                ToolRenderer::Write => {
                    BOX_PAD_Y
                        + title_rows(&write_title_line(b, t), wrap_w)
                        + write_content_height(b, expanded, wrap_w)
                        + BOX_PAD_Y
                }
                ToolRenderer::Custom => {
                    // 自定义渲染：标题 + 有序块（换行后的行数之和，Spacer 占一行）。
                    let mut rows = 0u16;
                    if let Some(custom) = b.custom.as_ref() {
                        rows += custom
                            .title
                            .iter()
                            .map(|line| title_rows(line, wrap_w))
                            .sum::<u16>();
                        for block in &custom.blocks {
                            rows += match block {
                                CustomRenderedBlock::Spacer => 1,
                                CustomRenderedBlock::Lines(lines) => lines
                                    .iter()
                                    .map(|line| title_rows(line, wrap_w))
                                    .sum::<u16>(),
                            };
                        }
                    }
                    BOX_PAD_Y + rows + BOX_PAD_Y
                }
                ToolRenderer::Fallback => {
                    // fallback renderer: title + (blank + wrapped args) +
                    // (blank + wrapped output preview + hint).
                    let mut content = 0u16;
                    if !b.tool_args.is_empty() {
                        let args_rows: usize = b
                            .tool_args
                            .lines()
                            .map(|l| visual_lines(l, wrap_w).len())
                            .sum();
                        content += 1 + args_rows as u16;
                    }
                    if !b.tool_output.is_empty() {
                        let limit = if expanded {
                            usize::MAX
                        } else {
                            FALLBACK_PREVIEW_LINES
                        };
                        let (rows, remaining) = preview_wrapped(&b.tool_output, wrap_w, limit);
                        let more = if remaining > 0 { 1 } else { 0 };
                        // TS `formatToolExecution` separates args and output
                        // with a blank line.
                        let blank = if b.tool_args.is_empty() { 0 } else { 1 };
                        content += blank + rows.len() as u16 + more;
                    }
                    BOX_PAD_Y + title_rows(&fallback_title_line(b, t), wrap_w) + content + BOX_PAD_Y
                }
            }
        }
        "user" => BOX_PAD_Y + b.md_lines.len() as u16 + BOX_PAD_Y,
        "system" => b.plain_lines.len() as u16,
        _ => {
            // Assistant: thinking section FIRST (blank + thinking lines +
            // trailing blank — TS renders content in order, thinking before
            // text), then text lines, then stop-reason notice (blank +
            // notice line).
            let mut h = 0u16;
            if !b.thinking_lines.is_empty() {
                h += 1 + b.thinking_lines.len() as u16 + 1;
            }
            h += b.md_lines.len() as u16;
            if b.stop_reason.is_some() {
                h += 2; // blank separator + notice line
            }
            h
        }
    }
}

/// One full-width background row (empty content) — box top/bottom padding.
fn render_bg_row(frame: &mut Buffer, area: Rect, y: i32, bg: Color) {
    if y >= area.top() as i32 && y < area.bottom() as i32 {
        frame.render_widget(
            Paragraph::new(Line::raw("")).style(Style::new().bg(bg)),
            Rect::new(area.x, y as u16, area.width, 1),
        );
    }
}

/// One content row inside a background box: `BOX_PAD_X` left padding, the
/// given spans, background fills the rest of the row (TS
/// `applyBackgroundToLine`).
fn render_boxed_row(
    frame: &mut Buffer,
    area: Rect,
    y: i32,
    bg: Color,
    mut spans: Vec<Span<'static>>,
) {
    if y >= area.top() as i32 && y < area.bottom() as i32 {
        let mut line = Line::raw(" ".repeat(BOX_PAD_X as usize));
        line.spans.append(&mut spans);
        frame.render_widget(
            Paragraph::new(line).style(Style::new().bg(bg)),
            Rect::new(area.x, y as u16, area.width, 1),
        );
    }
}

/// Startup header block (TS `builtInHeader`): logo + keybinding hints,
/// rendered at the top of the transcript.
fn render_header_block(frame: &mut Buffer, area: Rect, item: &BlockView, mut ly: i32) -> i32 {
    for line in item.md_lines.iter() {
        render_body_row(frame, area, ly, Paragraph::new(line.clone()));
        ly += 1;
    }
    ly
}
/// Tool box. Two paths, mirroring the TS original:
///
/// - **bash** (`core/tools/bash.ts` renderer): `$ {command}` bold title
///   (+ muted ` (timeout Ns)`), a blank line, then the output — when not
///   expanded the *tail* 5 visual lines with a leading
///   `... (N earlier lines, ctrl+o to expand)` hint, then a muted
///   `Elapsed {x.x}s` (running, re-rendered every tick) / `Took {x.x}s`
///   (finished) line.
/// - **fallback** (no registered renderer): bold tool-name title, blank
///   line + args JSON, the first 10 output lines with a trailing
///   `... (N more lines, ctrl+o to expand)` hint, no timer.
///
/// Output is plain `toolOutput` color in both paths (the TS renderers do
/// not diff-colorize). Returns the next row.
fn render_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
) -> i32 {
    let bg = tool_bg(t, item.tool_state.as_ref());
    // Box top padding.
    render_bg_row(frame, area, ly, bg);
    ly += 1;
    match tool_renderer(item) {
        ToolRenderer::Bash => {
            ly = render_bash_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
        ToolRenderer::Read => {
            ly = render_read_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
        ToolRenderer::Grep => {
            ly = render_grep_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
        ToolRenderer::Edit => {
            ly = render_edit_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
        ToolRenderer::Write => {
            ly = render_write_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
        ToolRenderer::Custom => ly = render_custom_tool_block(frame, area, item, t, ly, wrap_w, bg),
        ToolRenderer::Fallback => {
            ly = render_fallback_tool_block(frame, area, item, expanded, t, ly, wrap_w, bg)
        }
    }
    // Bottom padding.
    render_bg_row(frame, area, ly, bg);
    ly + 1
}

/// Build the bash title as a styled line: `$ {command}` bold
/// (+ `[invalid arg]` in error for a non-string command, `...` in
/// `toolOutput` when empty/missing), with the muted ` (timeout Ns)` suffix
/// appended to the same line so wrapping carries the suffix along (TS
/// `formatShellCall` returns one `Text` with all runs, then wraps it).
fn bash_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    let (command, timeout) = bash_call_args(&item.tool_args);
    let title_bold = Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD);
    let mut spans = match &command {
        BashCommandArg::Invalid => vec![
            Span::styled("$ ", title_bold),
            Span::styled(
                "[invalid arg]",
                Style::new().fg(t.error).add_modifier(Modifier::BOLD),
            ),
        ],
        BashCommandArg::Text(c) if c.is_empty() => vec![
            Span::styled("$ ", title_bold),
            Span::styled(
                "...",
                Style::new().fg(t.tool_output).add_modifier(Modifier::BOLD),
            ),
        ],
        BashCommandArg::Text(c) => vec![Span::styled(format!("$ {c}"), title_bold)],
    };
    if let Some(secs) = timeout {
        spans.push(Span::styled(
            format!(" (timeout {secs}s)"),
            Style::new().fg(t.muted),
        ));
    }
    Line::from(spans)
}

/// Visual rows a (styled) title line occupies at `wrap_w`. TS tool titles are
/// `Text` components that word-wrap, so a long title grows the box instead of
/// being clipped (see PORTING.md §5 #26).
fn title_rows(title: &Line<'static>, wrap_w: usize) -> u16 {
    word_wrap_line_with_joiners(title, wrap_w).0.len() as u16
}

/// Render a title line word-wrapped across as many rows as needed; returns the
/// number of rows consumed. Mirrors the TS `Text` component's
/// `wrapTextWithAnsi` (word-wrap, not clip).
fn render_wrapped_title(
    frame: &mut Buffer,
    area: Rect,
    ly: i32,
    bg: Color,
    title: &Line<'static>,
    wrap_w: usize,
) -> i32 {
    let (rows, _) = word_wrap_line_with_joiners(title, wrap_w);
    let mut y = ly;
    for row in rows {
        render_boxed_row(frame, area, y, bg, into_static_line(row).spans);
        y += 1;
    }
    y - ly
}

/// Clone a wrapped line into a `'static` line (the wrapper borrows its input,
/// but `render_boxed_row` takes `Span<'static>`; all span content here is
/// owned/basic-`'static`, so `into_owned` is cheap).
fn into_static_line(line: Line<'_>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|s| Span::styled(s.content.into_owned(), s.style))
        .collect();
    let mut out = Line::from(spans);
    out.style = line.style;
    out.alignment = line.alignment;
    out
}

/// Bash renderer rows (title through the timer line).
fn render_bash_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    // Title: `$ {command}` bold (+ `...` in toolOutput when empty/missing,
    // `[invalid arg]` in error when non-string), muted ` (timeout Ns)`
    // suffix (TS `formatShellCall`). Word-wrapped like the TS `Text`
    // component, so a long command spans multiple rows.
    let title = bash_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    // Blank line, then the output — only when the trimmed output is
    // non-empty (TS renderResult prepends a newline inside the output Text).
    // Rows come from the cached layout when available so a visible bash box
    // does not re-wrap its entire output on every frame.
    let (rows, skipped, empty) = match item.tool_layout.as_ref().and_then(|l| l.bash.as_ref()) {
        Some(bash) => (Arc::clone(&bash.rows), bash.skipped, bash.empty),
        None => {
            let output = bash_display_text(item);
            let empty = output.is_empty();
            let visual = visual_lines(&output, wrap_w);
            let (shown, skipped) = if expanded || visual.len() <= BASH_PREVIEW_LINES {
                (visual.len(), 0)
            } else {
                (
                    BASH_PREVIEW_LINES,
                    visual.len().saturating_sub(BASH_PREVIEW_LINES),
                )
            };
            let start = visual.len().saturating_sub(shown);
            let rows: Vec<String> = visual.into_iter().skip(start).collect();
            (Arc::new(rows), skipped, empty)
        }
    };
    if !empty {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        if skipped > 0 {
            // Leading hint (TS: `["", hint, ...tail]`).
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![
                    Span::styled(
                        format!("... ({skipped} earlier lines, "),
                        Style::new().fg(t.muted),
                    ),
                    Span::styled("ctrl+o", Style::new().fg(t.dim)),
                    Span::styled(" to expand)", Style::new().fg(t.muted)),
                ],
            );
            ly += 1;
        }
        for line in rows.iter() {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(line.clone(), Style::new().fg(t.tool_output))],
            );
            ly += 1;
        }
    }
    // Truncation warnings (TS: `\n` + warning text, before the timer).
    if let Some(warn) = bash_warning_text(item) {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        render_boxed_row(
            frame,
            area,
            ly,
            bg,
            vec![Span::styled(warn, Style::new().fg(t.warning))],
        );
        ly += 1;
    }
    // Timer: `Elapsed {x.x}s` while running (tick-driven re-render), else
    // `Took {x.x}s` (TS `formatDuration` = `(ms/1000).toFixed(1)` + "s").
    let finished = matches!(
        item.tool_state,
        Some(ToolCallState::Done | ToolCallState::Failed)
    );
    let ms: u128 = if finished {
        item.tool_ended_at
            .zip(item.tool_started_at)
            .map(|(e, s)| e.duration_since(s).as_millis())
            .unwrap_or(0)
    } else {
        item.tool_started_at
            .map(|s| s.elapsed().as_millis())
            .unwrap_or(0)
    };
    render_boxed_row(frame, area, ly, bg, vec![]);
    ly += 1;
    render_boxed_row(
        frame,
        area,
        ly,
        bg,
        vec![Span::styled(
            format!(
                "{} {}",
                if finished { "Took" } else { "Elapsed" },
                format_duration(ms)
            ),
            Style::new().fg(t.muted),
        )],
    );
    ly + 1
}

/// Shorten a path for display: `$HOME` → `~` (TS `shortenPath`).
fn shorten_path(path: &str, cwd: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    // v0.87.1 `shortenPath` uses a raw `startsWith(home)` (not a path-boundary
    // check), so `/Users/foo2` is shortened under `/Users/foo` upstream too.
    if !home.is_empty() && path.starts_with(&home) {
        return format!("~{}", &path[home.len()..]);
    }
    if path == cwd {
        return ".".to_string();
    }
    path.to_string()
}

/// Fallback title line: the tool name in bold `toolTitle` (TS
/// `formatToolExecution`).
fn fallback_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    Line::from(vec![Span::styled(
        item.tool_name.clone(),
        Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD),
    )])
}

/// Fallback renderer rows (no registered tool renderer — TS
/// `formatToolExecution`): bold tool-name title, blank + args JSON, first
/// 10 output lines + trailing `... (N more lines, ctrl+o to expand)`.
/// 扩展自定义渲染块：标题（粗体，word-wrap）+ 次要行（dim）+ 正文 +
/// 脚注（dim），空行分隔各段（和 TS `Container` 的 `Spacer(1)` 语义一致）。
fn render_custom_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    _t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    let Some(custom) = item.custom.as_ref() else {
        return ly;
    };
    for line in &custom.title {
        ly += render_wrapped_title(frame, area, ly, bg, line, wrap_w);
    }
    for block in &custom.blocks {
        match block {
            CustomRenderedBlock::Spacer => {
                render_boxed_row(frame, area, ly, bg, vec![]);
                ly += 1;
            }
            CustomRenderedBlock::Lines(lines) => {
                for line in lines {
                    ly += render_wrapped_title(frame, area, ly, bg, line, wrap_w);
                }
            }
        }
    }
    ly
}

fn render_fallback_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    // Title row (word-wrapped like TS `Text`).
    let title = fallback_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    // Args (TS fallback: blank line + JSON in the default text color,
    // word-wrapped by the Text renderer).
    if !item.tool_args.is_empty() {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        for line in item.tool_args.lines() {
            for row in visual_lines(line, wrap_w) {
                render_boxed_row(frame, area, ly, bg, vec![Span::raw(row)]);
                ly += 1;
            }
        }
    }
    // Output rows (TS `formatToolExecution` separates args and output with
    // a blank line; the output previews the first 10 raw lines, each
    // word-wrapped like the Text renderer).
    if !item.tool_output.is_empty() {
        if !item.tool_args.is_empty() {
            render_boxed_row(frame, area, ly, bg, vec![]);
            ly += 1;
        }
        let limit = if expanded {
            usize::MAX
        } else {
            FALLBACK_PREVIEW_LINES
        };
        let (rows, remaining) = preview_wrapped(&item.tool_output, wrap_w, limit);
        for row in rows {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(row, Style::new().fg(t.tool_output))],
            );
            ly += 1;
        }
        if remaining > 0 {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![
                    Span::styled(
                        format!("... ({remaining} more lines, "),
                        Style::new().fg(t.muted),
                    ),
                    Span::styled("ctrl+o", Style::new().fg(t.dim)),
                    Span::styled(" to expand)", Style::new().fg(t.muted)),
                ],
            );
            ly += 1;
        }
    }
    ly
}

/// Extract `file_path ?? path`, `offset`, `limit` from the read args JSON.
fn read_call_args(args: &str) -> (StrArg, Option<u64>, Option<u64>) {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or(serde_json::Value::Null);
    let path = file_path_arg(&v);
    let offset = v.get("offset").and_then(|o| o.as_u64());
    let limit = v.get("limit").and_then(|l| l.as_u64());
    (path, offset, limit)
}

/// Read title line: `read {path}{:range}` (TS `formatReadCall`).
fn read_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    let (path, offset, limit) = read_call_args(&item.tool_args);
    let path_display = match path {
        StrArg::Invalid => Span::styled("[invalid arg]", Style::new().fg(t.error)),
        StrArg::Empty => Span::styled("...", Style::new().fg(t.tool_output)),
        StrArg::Text(p) => Span::styled(shorten_path(&p, &item.cwd), Style::new().fg(t.accent)),
    };
    let mut spans = vec![
        Span::styled(
            "read",
            Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        path_display,
    ];
    if offset.is_some() || limit.is_some() {
        let start_line = offset.unwrap_or(1);
        let end_line = limit.map(|l| start_line + l - 1);
        let range = match end_line {
            Some(e) => format!(":{start_line}-{e}"),
            None => format!(":{start_line}"),
        };
        spans.push(Span::styled(range, Style::new().fg(t.warning)));
    }
    Line::from(spans)
}

/// Read renderer (TS `formatReadCall`/`formatReadResult`): the title is
/// `read {path}{:range}` — `read` bold, path accent, range warning — and
/// the content only renders when expanded or the tool errored (collapsed
/// success shows just the title, matching TS `formatReadResult` returning
/// "" unless expanded). Content lines are word-wrapped like the TS Text
/// renderer, and truncation warnings render below the preview.
fn render_read_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    let title = read_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    if read_content_visible(item, expanded) {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        // TS `formatReadResult`: `maxLines = options.expanded ? lines.length : 10`
        // — expanded shows the whole result (ctrl+o actually expands).
        let limit = if expanded {
            usize::MAX
        } else {
            READ_PREVIEW_LINES
        };
        let (rows, remaining) = preview_wrapped(item.tool_output.trim_end(), wrap_w, limit);
        for row in rows {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(row, Style::new().fg(t.tool_output))],
            );
            ly += 1;
        }
        if remaining > 0 {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![
                    Span::styled(
                        format!("... ({remaining} more lines, "),
                        Style::new().fg(t.muted),
                    ),
                    Span::styled("ctrl+o", Style::new().fg(t.dim)),
                    Span::styled(" to expand)", Style::new().fg(t.muted)),
                ],
            );
            ly += 1;
        }
        // read truncation warnings (TS `formatReadResult`).
        if let Some(warn) = read_warning_text(item) {
            render_boxed_row(frame, area, ly, bg, vec![]);
            ly += 1;
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(warn, Style::new().fg(t.warning))],
            );
            ly += 1;
        }
    }
    ly
}

/// Grep title line: `grep /{pattern}/ in {path} ({glob}) limit {n}`
/// (TS `formatGrepCall`).
fn grep_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    let v: serde_json::Value =
        serde_json::from_str(&item.tool_args).unwrap_or(serde_json::Value::Null);
    let pattern_arg = str_arg(v.get("pattern"));
    let path_arg = str_arg(v.get("path"));
    let glob = v.get("glob").and_then(|g| g.as_str()).map(str::to_string);
    let limit = v.get("limit").and_then(|l| l.as_u64());

    let pattern_display = match pattern_arg {
        StrArg::Invalid => Span::styled("[invalid arg]", Style::new().fg(t.error)),
        StrArg::Empty => Span::styled("//", Style::new().fg(t.accent)),
        StrArg::Text(p) => Span::styled(format!("/{p}/"), Style::new().fg(t.accent)),
    };
    let path_text = match path_arg {
        StrArg::Invalid => None,
        StrArg::Empty => Some(".".to_string()),
        StrArg::Text(p) if p.is_empty() => Some(".".to_string()),
        StrArg::Text(p) => Some(p),
    };
    let mut spans = vec![
        Span::styled(
            "grep",
            Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        pattern_display,
        Span::styled(" in ", Style::new().fg(t.tool_output)),
        match path_text {
            Some(p) => Span::styled(shorten_path(&p, &item.cwd), Style::new().fg(t.tool_output)),
            None => Span::styled("[invalid arg]", Style::new().fg(t.error)),
        },
    ];
    if let Some(g) = glob {
        spans.push(Span::styled(
            format!(" ({g})"),
            Style::new().fg(t.tool_output),
        ));
    }
    if let Some(n) = limit {
        spans.push(Span::styled(
            format!(" limit {n}"),
            Style::new().fg(t.tool_output),
        ));
    }
    Line::from(spans)
}

/// Grep renderer (TS `formatGrepCall`/`formatGrepResult`): title
/// `grep /{pattern}/ in {path} ({glob}) limit {n}`, the output previewed
/// to 15 wrapped raw lines, and the truncation warning
/// `[Truncated: ...]` when the match/byte/line limits were hit.
fn render_grep_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    let title = grep_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    let output = item.tool_output.trim();
    if !output.is_empty() {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        let limit = if expanded { usize::MAX } else { 15 };
        let (rows, remaining) = preview_wrapped(output, wrap_w, limit);
        for row in rows {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(row, Style::new().fg(t.tool_output))],
            );
            ly += 1;
        }
        if remaining > 0 {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![
                    Span::styled(
                        format!("... ({remaining} more lines, "),
                        Style::new().fg(t.muted),
                    ),
                    Span::styled("ctrl+o", Style::new().fg(t.dim)),
                    Span::styled(" to expand)", Style::new().fg(t.muted)),
                ],
            );
            ly += 1;
        }
    }
    // grep truncation warnings (TS `formatGrepResult`).
    if let Some(warn) = grep_warning_text(item) {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        render_boxed_row(
            frame,
            area,
            ly,
            bg,
            vec![Span::styled(warn, Style::new().fg(t.warning))],
        );
        ly += 1;
    }
    ly
}

/// Write `content` display arg (TS `str()` in render-utils.ts): a non-string
/// non-null value is invalid → `[invalid content arg - expected string]`; a
/// string (possibly empty) renders normally.
enum WriteContentArg {
    Invalid,
    Text(String),
}

/// Write path display arg: `str(args?.file_path ?? args?.path)` (TS
/// `renderToolPath`). Non-string non-null → `[invalid arg]`.
enum WritePathArg {
    Invalid,
    Text(String),
}

/// Extract `file_path ?? path` / `content` from the write args JSON.
/// `file_path` wins over `path` but only when non-null (TS
/// `args?.file_path ?? args?.path`), and a present-but-non-string value is
/// used as-is (the `??` only falls back on null/undefined) → `Invalid`.
/// `str()` maps null/undefined to `""` (empty renders `...`/title-only),
/// not to an invalid arg.
fn write_call_args(args: &str) -> (WritePathArg, WriteContentArg) {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or(serde_json::Value::Null);
    let path = match v
        .get("file_path")
        .filter(|p| !p.is_null())
        .or_else(|| v.get("path"))
    {
        Some(p) if p.is_string() => WritePathArg::Text(p.as_str().unwrap_or("").to_string()),
        Some(p) if p.is_null() => WritePathArg::Text(String::new()),
        Some(_) => WritePathArg::Invalid,
        None => WritePathArg::Text(String::new()),
    };
    let content = match v.get("content") {
        Some(c) if c.is_string() => WriteContentArg::Text(c.as_str().unwrap_or("").to_string()),
        Some(c) if c.is_null() => WriteContentArg::Text(String::new()),
        Some(_) => WriteContentArg::Invalid,
        None => WriteContentArg::Text(String::new()),
    };
    (path, content)
}

/// Write title line: `write {path}` (`write` bold, path accent via
/// `renderToolPath`; invalid → error `[invalid arg]`, empty → `...`).
fn write_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    let (path_arg, _content_arg) = write_call_args(&item.tool_args);
    let path_display = match path_arg {
        WritePathArg::Invalid => Span::styled("[invalid arg]", Style::new().fg(t.error)),
        WritePathArg::Text(p) if p.is_empty() => {
            Span::styled("...", Style::new().fg(t.tool_output))
        }
        WritePathArg::Text(p) => {
            Span::styled(shorten_path(&p, &item.cwd), Style::new().fg(t.accent))
        }
    };
    Line::from(vec![
        Span::styled(
            "write",
            Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        path_display,
    ])
}

/// Write renderer (TS `formatWriteCall`/`formatWriteResult`): the title is
/// `write {path}` (`write` bold, path accent via `renderToolPath`), then a
/// blank line and the first 10 content lines (from `args.content`, not the
/// result output) word-wrapped with a trailing `... (N more lines, M total,
/// ctrl+o to expand)` hint. Content renders without syntax highlighting
/// (TS only highlights when `getLanguageFromPath` resolves a lang; the Rust
/// tool renderers resolve none). An invalid `content` arg renders the error
/// `[invalid content arg - expected string]`; an error result renders the
/// output in `error` color (TS `formatWriteResult`).
fn render_write_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    let (_path_arg, content_arg) = write_call_args(&item.tool_args);
    let title = write_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    match content_arg {
        WriteContentArg::Invalid => {
            render_boxed_row(frame, area, ly, bg, vec![]);
            ly += 1;
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(
                    "[invalid content arg - expected string]",
                    Style::new().fg(t.error),
                )],
            );
            ly += 1;
        }
        WriteContentArg::Text(content) if !content.is_empty() => {
            // TS: `normalizeDisplayText` (drop \r) → split on \n → trim
            // trailing empty lines; each shown line gets `replaceTabs`.
            let display = content.replace('\r', "");
            let mut lines: Vec<&str> = display.split('\n').collect();
            while matches!(lines.last(), Some(l) if l.is_empty()) {
                lines.pop();
            }
            let total = lines.len();
            render_boxed_row(frame, area, ly, bg, vec![]);
            ly += 1;
            let shown = if expanded { total } else { total.min(10) };
            for line in lines.iter().take(shown) {
                let replaced = line.replace('\t', "   ");
                for row in visual_lines(&replaced, wrap_w) {
                    render_boxed_row(
                        frame,
                        area,
                        ly,
                        bg,
                        vec![Span::styled(row, Style::new().fg(t.tool_output))],
                    );
                    ly += 1;
                }
            }
            let remaining = total - shown;
            if remaining > 0 {
                render_boxed_row(
                    frame,
                    area,
                    ly,
                    bg,
                    vec![
                        Span::styled(
                            format!("... ({remaining} more lines, {total} total, "),
                            Style::new().fg(t.muted),
                        ),
                        Span::styled("ctrl+o", Style::new().fg(t.dim)),
                        Span::styled(" to expand)", Style::new().fg(t.muted)),
                    ],
                );
                ly += 1;
            }
        }
        WriteContentArg::Text(_) => {}
    }
    // Error result (TS `formatWriteResult`): a blank line + the output in
    // error color; a successful result renders nothing extra.
    if matches!(item.tool_state, Some(ToolCallState::Failed)) && !item.tool_output.trim().is_empty()
    {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        for row in visual_lines(item.tool_output.trim(), wrap_w) {
            render_boxed_row(
                frame,
                area,
                ly,
                bg,
                vec![Span::styled(row, Style::new().fg(t.error))],
            );
            ly += 1;
        }
    }
    ly
}

/// Write content preview: (wrapped rows, remaining hidden lines, whether
/// the `content` arg was invalid, whether the content string was non-empty).
/// TS `formatWriteCall` shows the first 10 (or all when expanded) content
/// lines with a trailing more-hint; a non-empty content string always adds
/// the blank separator (even when it normalizes to zero lines, matching TS
/// `\n\n` + empty join).
fn write_preview(b: &BlockView, expanded: bool, wrap_w: usize) -> (usize, usize, bool, bool) {
    let (_path, content) = write_call_args(&b.tool_args);
    match content {
        WriteContentArg::Invalid => (1, 0, true, false),
        WriteContentArg::Text(c) if c.is_empty() => (0, 0, false, false),
        WriteContentArg::Text(c) => {
            let display = c.replace('\r', "");
            let mut lines: Vec<&str> = display.split('\n').collect();
            while matches!(lines.last(), Some(l) if l.is_empty()) {
                lines.pop();
            }
            let total = lines.len();
            let shown = if expanded { total } else { total.min(10) };
            let mut rows = 0usize;
            for line in lines.iter().take(shown) {
                rows += visual_lines(&line.replace('\t', "   "), wrap_w).len();
            }
            (rows, total - shown, false, true)
        }
    }
}

/// Height of the write block content below the title row — mirrors
/// `render_write_tool_block` row-for-row (blank separators, wrapped content
/// lines, more hint, invalid-arg error, error-result output).
fn write_content_height(b: &BlockView, expanded: bool, wrap_w: usize) -> u16 {
    let (rows, remaining, invalid, non_empty) = write_preview(b, expanded, wrap_w);
    let mut h = if invalid {
        // blank + error line.
        2
    } else if non_empty {
        // blank separator + wrapped lines + optional more-hint.
        1 + rows + if remaining > 0 { 1 } else { 0 }
    } else {
        0
    };
    // Error result (TS `formatWriteResult`): blank + error output rows.
    if matches!(b.tool_state, Some(ToolCallState::Failed)) && !b.tool_output.trim().is_empty() {
        h += 1 + visual_lines(b.tool_output.trim(), wrap_w).len();
    }
    h as u16
}

/// Edit title line: `edit {path}` (TS `formatEditCall`).
fn edit_title_line(item: &BlockView, t: &Theme) -> Line<'static> {
    let v: serde_json::Value =
        serde_json::from_str(&item.tool_args).unwrap_or(serde_json::Value::Null);
    let path_display = match file_path_arg(&v) {
        StrArg::Invalid => Span::styled("[invalid arg]", Style::new().fg(t.error)),
        StrArg::Empty => Span::styled("...", Style::new().fg(t.tool_output)),
        StrArg::Text(p) => Span::styled(shorten_path(&p, &item.cwd), Style::new().fg(t.accent)),
    };
    Line::from(vec![
        Span::styled(
            "edit",
            Style::new().fg(t.tool_title).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        path_display,
    ])
}

/// Edit renderer (TS `formatEditCall`): title `edit {path}`; the diff
/// text renders with diff syntax highlighting (TS `renderDiff`:
/// `-`/`+`/context lines in toolDiffRemoved/toolDiffAdded/toolDiffContext,
/// single-line modifications get intra-line word highlighting).
fn render_edit_tool_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    _expanded: bool,
    t: &Theme,
    mut ly: i32,
    wrap_w: usize,
    bg: Color,
) -> i32 {
    let title = edit_title_line(item, t);
    ly += render_wrapped_title(frame, area, ly, bg, &title, wrap_w);
    if !item.tool_output.is_empty() {
        render_boxed_row(frame, area, ly, bg, vec![]);
        ly += 1;
        let lines: Vec<&str> = item.tool_output.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let consumed = render_edit_diff_line(frame, area, ly, bg, &lines, i, t);
            ly += consumed as i32;
            i += consumed;
        }
    }
    ly
}

fn tool_bg(t: &Theme, state: Option<&ToolCallState>) -> Color {
    match state {
        Some(ToolCallState::Failed) => t.tool_error_bg,
        Some(ToolCallState::Done) => t.tool_success_bg,
        _ => t.tool_pending_bg,
    }
}

/// User message: full-width box (`userMessageBg`, TS
/// `UserMessageComponent`) with markdown content — never truncated (the
/// transcript scrolls instead).
fn render_user_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    t: &Theme,
    mut ly: i32,
) -> i32 {
    let bg = t.user_message_bg;
    render_bg_row(frame, area, ly, bg);
    ly += 1;
    for line in item.md_lines.iter() {
        let mut l = Line::raw(" ".repeat(BOX_PAD_X as usize));
        l.spans.extend(line.spans.clone());
        render_body_row(
            frame,
            area,
            ly,
            Paragraph::new(l).style(Style::new().bg(bg)),
        );
        ly += 1;
    }
    render_bg_row(frame, area, ly, bg);
    ly + 1
}

/// Assistant message: plain markdown rows with the TS `outputPad` (1-cell
/// horizontal margin), no background — never truncated (the transcript
/// scrolls). Thinking content renders below the text in `thinkingText`
/// italic (TS `AssistantMessageComponent`), and a terminal stop reason
/// renders a TS-style notice in the error color.
fn render_assistant_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    t: &Theme,
    mut ly: i32,
) -> i32 {
    // Thinking section FIRST (TS `AssistantMessageComponent.updateContent`
    // renders `message.content` in order — the model emits thinking blocks
    // before the text, so thinking renders above the body). Blank separator
    // + thinking lines in thinkingText italic (TS `Markdown(thinking, pad,
    // 0, { color: thinkingText, italic: true })`).
    if !item.thinking_lines.is_empty() {
        render_body_row(frame, area, ly, Paragraph::new(Line::raw("")));
        ly += 1;
        for line in item.thinking_lines.iter() {
            let mut l = Line::raw("");
            l.spans.extend(line.spans.iter().map(|s| {
                Span::styled(
                    s.content.clone(),
                    s.style.fg(t.thinking_text).add_modifier(Modifier::ITALIC),
                )
            }));
            render_body_row(frame, area, ly, Paragraph::new(l));
            ly += 1;
        }
        // TS: Spacer(1) after the thinking run when body text follows.
        render_body_row(frame, area, ly, Paragraph::new(Line::raw("")));
        ly += 1;
    }
    for line in item.md_lines.iter() {
        render_body_row(frame, area, ly, Paragraph::new(line.clone()));
        ly += 1;
    }
    // Stop-reason notice (TS: Spacer + Text in error color).
    if let Some(reason) = item.stop_reason {
        let msg = match reason {
            StopReason::Length => "Response was truncated before completion.".to_string(),
            StopReason::Aborted => item
                .error_message
                .as_deref()
                .filter(|message| !message.is_empty() && *message != "Request was aborted")
                .unwrap_or("Operation aborted")
                .to_string(),
            StopReason::Error => format!(
                "Error: {}",
                item.error_message
                    .as_deref()
                    .filter(|message| !message.is_empty())
                    .unwrap_or("Unknown error")
            ),
        };
        render_body_row(frame, area, ly, Paragraph::new(Line::raw("")));
        ly += 1;
        render_body_row(
            frame,
            area,
            ly,
            Paragraph::new(Line::from(Span::styled(msg, Style::new().fg(t.error)))),
        );
        ly += 1;
    }
    ly
}

/// System notice: plain text rows in muted (TS status notices are plain
/// `Text` in dim/muted) — never truncated.
fn render_system_block(
    frame: &mut Buffer,
    area: Rect,
    item: &BlockView,
    t: &Theme,
    mut ly: i32,
) -> i32 {
    for line in &item.plain_lines {
        render_body_row(
            frame,
            area,
            ly,
            Paragraph::new(Line::from(Span::styled(
                line.clone(),
                Style::new().fg(t.muted),
            ))),
        );
        ly += 1;
    }
    ly
}

// ============================================================================
// Editor (chat input) — TS bordered editor
// ============================================================================

/// Wrap the input into display rows at the editor's layout width and return
/// `(rows, cursor_row, cursor_col)`. Wrapping is per display column
/// (CJK-aware), never splitting a glyph; the cursor lands in the row that
/// contains its byte offset.
fn input_layout_rows(input: &Input, layout_width: usize) -> (Vec<String>, usize, usize) {
    let layout_width = layout_width.max(1);
    let text = input.value();
    let cursor = input.cursor_pos();
    let mut rows: Vec<String> = Vec::new();
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut line_start = 0usize;
    let mut row_idx = 0usize;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        let mut within = 0usize;
        for (row_text, bytes) in wrap_line(line, layout_width) {
            let row_start = line_start + within;
            let row_end = row_start + bytes;
            if cursor >= row_start && cursor <= row_end {
                cursor_row = row_idx;
                cursor_col =
                    unicode_width::UnicodeWidthStr::width(&line[within..(cursor - line_start)]);
            }
            rows.push(row_text);
            within += bytes;
            row_idx += 1;
        }
        line_start = line_end + 1;
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    (rows, cursor_row, cursor_col)
}

/// Greedy per-column wrap of one logical line; returns `(row_text, bytes)`
/// pairs. Wide glyphs that don't fit start their own (necessarily
/// over-wide) row rather than being split.
fn wrap_line(line: &str, width: usize) -> Vec<(String, usize)> {
    if line.is_empty() {
        return vec![(String::new(), 0)];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut col = 0usize;
    for (idx, ch) in line.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + w > width && col > 0 {
            out.push((line[start..idx].to_string(), idx - start));
            start = idx;
            col = 0;
        }
        col += w;
    }
    out.push((line[start..].to_string(), line.len() - start));
    out
}

fn render_input(model: &mut Model, frame: &mut Frame, area: Rect, t: &Theme) {
    // TS editor: `─` top border, content rows, `─` bottom border
    // (borderMuted); content scrolls to keep the cursor visible. The
    // completion menu renders BELOW the bottom border (TS `Editor::render`
    // pushes the autocomplete lines after `renderBottomBorder`).
    let layout_width = editor_layout_width(area.width);
    let (rows, cursor_row, cursor_col) = input_layout_rows(&model.input, layout_width);
    let completion = completer_rows(&model.completer);
    let content_rows = (area.height.saturating_sub(2).saturating_sub(completion)).max(1) as usize;
    let max_scroll = rows.len().saturating_sub(content_rows);
    let scroll = cursor_row
        .saturating_sub(content_rows.saturating_sub(1))
        .min(max_scroll);

    let border_style = Style::new().fg(t.border_muted);
    let border_line = || Line::from(Span::styled("─".repeat(area.width as usize), border_style));
    frame.render_widget(
        Paragraph::new(border_line()),
        Rect::new(area.x, area.y, area.width, 1),
    );

    let mut content_used = 0usize;
    for (i, row) in rows.iter().enumerate().skip(scroll).take(content_rows) {
        let y = area.y + 1 + (i - scroll) as u16;
        frame.render_widget(
            Paragraph::new(Line::raw(row.clone())),
            Rect::new(area.x, y, area.width, 1),
        );
        content_used += 1;
    }

    // Bottom border sits right after the visible content (TS renders it
    // before the autocomplete list).
    let bottom_y = area.y + 1 + content_used as u16;
    if bottom_y < area.y + area.height {
        frame.render_widget(
            Paragraph::new(border_line()),
            Rect::new(area.x, bottom_y, area.width, 1),
        );
    }

    if model.completer.visible && completion > 0 {
        let menu_y = bottom_y + 1;
        let comp_area = Rect::new(area.x, menu_y, area.width, completion);
        model.completer.render_rows(frame, comp_area, t);
    }

    let cursor_visible = cursor_row - scroll;
    let cx = (area.x + cursor_col as u16).min(area.x + area.width.saturating_sub(1));
    let cy = area.y + 1 + cursor_visible as u16;
    // 行级渲染器（line_screen）需要光标位置：view() 里 set_cursor_position
    // 只对 ratatui 的 draw 生效，自定义渲染路径从 model 读取。
    model.cursor_pos = Some((cx, cy));
    frame.set_cursor_position((cx, cy));
}

// ============================================================================
// Footer — TS two-line footer
// ============================================================================

/// Truncate a string to a display width, appending a suffix when cut (TS
/// `truncateToWidth(text, width, suffix)`).
pub(crate) fn truncate_to_width_suffix(s: &str, width: usize, suffix: &str) -> String {
    let w = unicode_width::UnicodeWidthStr::width(s);
    if w <= width {
        return s.to_string();
    }
    let sw = unicode_width::UnicodeWidthStr::width(suffix);
    let mut out = String::new();
    let mut col = 0usize;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + cw + sw > width {
            break;
        }
        out.push(ch);
        col += cw;
    }
    format!("{out}{suffix}")
}

/// Truncate a string to a display width, appending "..." when cut.
pub(crate) fn truncate_to_width(s: &str, width: usize) -> String {
    truncate_to_width_suffix(s, width, "...")
}

/// Lexically normalize a path (resolve `.`/`..` without touching the
/// filesystem) — TS `node:path` `resolve` semantics.
fn lexical_normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a path to an absolute, normalized form (relative paths are joined
/// onto the process cwd) — TS `path.resolve`.
fn resolve_path(path: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        lexical_normalize(p)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        lexical_normalize(&cwd.join(p))
    }
}

/// Lexically compute `to` relative to `from` — TS `path.relative`. Returns
/// `None` when the paths share no root (so the target is not inside `from`).
fn relative_path(from: &std::path::Path, to: &std::path::Path) -> Option<std::path::PathBuf> {
    let from_comps: Vec<_> = from.components().collect();
    let to_comps: Vec<_> = to.components().collect();
    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    if common == 0 && (!from_comps.is_empty() || !to_comps.is_empty()) {
        return None;
    }
    let mut rel = std::path::PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &to_comps[common..] {
        rel.push(comp.as_os_str());
    }
    Some(rel)
}

/// Replace the home directory prefix with `~`, only when `cwd` really is the
/// home directory or a descendant — TS `formatCwdForFooter`. Sibling paths
/// that merely share the home prefix (e.g. `/home/user2` with home
/// `/home/user`) are left untouched.
fn format_cwd_for_footer(cwd: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return cwd.to_string();
    };
    let resolved_cwd = resolve_path(cwd);
    let resolved_home = resolve_path(home);
    let Some(rel) = relative_path(&resolved_home, &resolved_cwd) else {
        return cwd.to_string();
    };
    let rel_str = rel.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    let is_inside = rel.as_os_str().is_empty()
        || (rel_str != ".." && !rel_str.starts_with(&format!("..{sep}")) && !rel.is_absolute());
    if !is_inside {
        return cwd.to_string();
    }
    if rel.as_os_str().is_empty() {
        "~".to_string()
    } else {
        format!("~{sep}{rel_str}")
    }
}

/// Truncate a styled span sequence to a display width, appending a dim `...`
/// when it does not fit (TS `truncateToWidth(statsLeft, width, "...")`).
fn truncate_spans_to_width(
    spans: Vec<Span<'static>>,
    width: usize,
    suffix_style: Style,
) -> Vec<Span<'static>> {
    let total: usize = spans
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if total <= width {
        return spans;
    }
    let (target, suffix) = if width >= 3 {
        (width - 3, "...")
    } else {
        (width, "")
    };
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    for s in spans {
        if col >= target {
            break;
        }
        let text = s.content.as_ref();
        let tw = unicode_width::UnicodeWidthStr::width(text);
        if col + tw <= target {
            col += tw;
            out.push(s);
        } else {
            let keep = target - col;
            let mut kept = String::new();
            let mut c = 0usize;
            for ch in text.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if c + cw > keep {
                    break;
                }
                kept.push(ch);
                c += cw;
            }
            out.push(Span::styled(kept, s.style));
            break;
        }
    }
    if !suffix.is_empty() {
        out.push(Span::styled(suffix.to_string(), suffix_style));
    }
    out
}

/// Format token counts for the compact footer display (TS
/// `formatTokens()`).
fn footer_tokens(count: u64) -> String {
    format_tokens(count)
}

/// TS `FooterComponent`: line 1 is the working directory (with the git
/// branch and session name) in dim; line 2 is the stats (`↑in ↓out Rcache
/// Wcache CH% $cost ctx%/window (auto)`, context colorized by threshold)
/// with the model name right-aligned (provider prefix when known, thinking
/// level when the model reasons).
fn render_footer(model: &Model, frame: &mut Frame, area: Rect, t: &Theme) {
    let width = area.width as usize;
    if area.height > 0 {
        // Line 1: `~/path (branch) • sessionName` in dim.
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::var("USERPROFILE").ok().filter(|h| !h.is_empty()));
        let cwd: String = if model.cwd.is_empty() {
            "~".into()
        } else {
            format_cwd_for_footer(&model.cwd, home.as_deref())
        };
        let mut pwd = cwd;
        if let Some(branch) = &model.git_branch {
            pwd = format!("{pwd} ({branch})");
        }
        if let Some(name) = &model.session_name {
            pwd = format!("{pwd} \u{2022} {name}");
        }
        let pwd = truncate_to_width(&pwd, width);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(pwd, Style::new().fg(t.dim)))),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    if area.height > 1 {
        // Line 2: stats left (dim, context % colorized by threshold) +
        // right-aligned model label (dim).
        let u = &model.usage_totals;
        let mut left_spans: Vec<Span<'static>> = Vec::new();
        let dim = |s: String| Span::styled(s, Style::new().fg(t.dim));
        // TS joins the stats parts with a single space.
        let push_part = |spans: &mut Vec<Span<'static>>, s: String| {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(dim(s));
        };
        if u.input > 0 {
            push_part(
                &mut left_spans,
                format!("\u{2191}{}", footer_tokens(u.input)),
            );
        }
        if u.output > 0 {
            push_part(
                &mut left_spans,
                format!("\u{2193}{}", footer_tokens(u.output)),
            );
        }
        if u.cache_read > 0 {
            push_part(&mut left_spans, format!("R{}", footer_tokens(u.cache_read)));
        }
        if u.cache_write > 0 {
            push_part(
                &mut left_spans,
                format!("W{}", footer_tokens(u.cache_write)),
            );
        }
        if u.cache_read > 0 || u.cache_write > 0 {
            if let Some(rate) = u.cache_hit_rate {
                push_part(
                    &mut left_spans,
                    format!("CH{}%", crate::text_utils::to_fixed(rate, 1)),
                );
            }
        }
        if u.cost > 0.0 || model.using_subscription {
            let sub = if model.using_subscription {
                " (sub)"
            } else {
                ""
            };
            push_part(
                &mut left_spans,
                format!("${}{sub}", crate::text_utils::to_fixed(u.cost, 3)),
            );
        }
        // Context display: `{pct}%/{window} (auto)` — colorized by
        // threshold (error >90, warning >70), `?/{window}` when unknown.
        let pct = model.context_usage_pct;
        let ctx_col = if pct > CTX_ERROR_PCT as f64 {
            t.error
        } else if pct > CTX_WARNING_PCT as f64 {
            t.warning
        } else {
            t.dim
        };
        let window = footer_tokens(model.context_window);
        let auto = if model.auto_compact { " (auto)" } else { "" };
        let ctx_display = if model.context_usage_known {
            format!("{}%/{window}{auto}", crate::text_utils::to_fixed(pct, 1))
        } else {
            format!("?/{window}{auto}")
        };
        if !left_spans.is_empty() {
            left_spans.push(Span::raw(" "));
        }
        left_spans.push(Span::styled(ctx_display, Style::new().fg(ctx_col)));
        // Experimental badge (`PI_EXPERIMENTAL=1`): dim bullet + bold warning
        // `xp` (TS `• xp`).
        if model.experimental {
            left_spans.push(Span::raw(" "));
            left_spans.push(Span::styled("\u{2022}", Style::new().fg(t.dim)));
            left_spans.push(Span::raw(" "));
            left_spans.push(Span::styled(
                "xp",
                Style::new().fg(t.warning).add_modifier(Modifier::BOLD),
            ));
        }
        // TS truncates the stats string to the terminal width with a dim
        // ellipsis before laying out the right-aligned model label.
        let mut left_spans = truncate_spans_to_width(left_spans, width, Style::new().fg(t.dim));

        // Right side: `(provider) model • thinking` when the model reasons.
        let model_name = if model.model_name.is_empty() {
            "no-model".to_string()
        } else {
            model.model_name.clone()
        };
        let mut right_side = model_name.clone();
        if model.reasoning {
            let level = model
                .thinking_level
                .clone()
                .unwrap_or_else(|| "off".to_string());
            right_side = if level == "off" {
                format!("{model_name} \u{2022} thinking off")
            } else {
                format!("{model_name} \u{2022} {level}")
            };
        }
        if model.available_provider_count > 1 {
            if let Some(provider) = &model.provider {
                let with_provider = format!("({provider}) {right_side}");
                let left_w: usize = left_spans
                    .iter()
                    .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                    .sum();
                if left_w + 2 + unicode_width::UnicodeWidthStr::width(with_provider.as_str())
                    <= width
                {
                    right_side = with_provider;
                }
            }
        }

        let left_w: usize = left_spans
            .iter()
            .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
            .sum();
        let right_w = unicode_width::UnicodeWidthStr::width(right_side.as_str());
        let min_pad = 2usize;
        let (right, right_w) = if left_w + min_pad + right_w <= width {
            (right_side, right_w)
        } else if width > left_w + min_pad {
            let truncated = truncate_to_width_suffix(&right_side, width - left_w - min_pad, "");
            let tw = unicode_width::UnicodeWidthStr::width(truncated.as_str());
            (truncated, tw)
        } else {
            (String::new(), 0)
        };
        let padding = " ".repeat(width.saturating_sub(left_w + right_w));
        left_spans.push(Span::raw(padding));
        left_spans.push(Span::styled(right, Style::new().fg(t.dim)));
        let line = Line::from(left_spans);
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
    }
}

// ============================================================================
// Dialog / Select
// ============================================================================

fn render_dialog(model: &Model, frame: &mut Frame, area: Rect, t: &Theme) {
    let d = match &model.dialog {
        Some(d) => d,
        None => return,
    };
    frame.render_widget(Clear, area);
    let dw = (area.width / 3 * 2)
        .max(40)
        .min(area.width.saturating_sub(4));
    let dh = 7u16 + d.message.lines().count() as u16;
    // Center inside the visible screen (alt screen = the whole area).
    let dh = dh.min(area.height.max(3));
    let da = Rect::new(
        (area.width - dw) / 2,
        (area.height.saturating_sub(dh)) / 2,
        dw,
        dh,
    );
    frame.render_widget(Clear, da);
    // Bordered modal window (TS modals draw a border around the overlay).
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(t.border))
            .title(format!(" {} ", d.title))
            .title_style(Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
        da,
    );
    let inner = da.inner(ratatui::layout::Margin::new(1, 1));
    let mut y = inner.y;
    for line in d.message.lines() {
        if y < inner.y + inner.height {
            frame.render_widget(
                Paragraph::new(Line::from(Span::raw(line.to_string()))),
                Rect::new(inner.x, y, inner.width, 1),
            );
            y += 1;
        }
    }
    let ba = Rect::new(inner.x, da.y + dh - 2, inner.width, 1);
    let tw: usize = d
        .buttons
        .iter()
        .map(|b| {
            b.label.len()
                + 2
                + if matches!(b.action, DialogAction::ConfirmAlways) {
                    2
                } else {
                    0
                }
        })
        .sum();
    let sp = (inner.width as usize).saturating_sub(tw) / (d.buttons.len() + 1).max(1);
    let mut spans = vec![Span::raw(" ".repeat(sp))];
    for (i, btn) in d.buttons.iter().enumerate() {
        let s = if i == d.selected {
            Style::new()
                .fg(t.text)
                .bg(t.selected_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(t.muted)
        };
        let lbl = if matches!(btn.action, DialogAction::ConfirmAlways) {
            format!(" {} [A] ", btn.label)
        } else {
            format!(" {} ", btn.label)
        };
        spans.push(Span::styled(lbl, s));
        spans.push(Span::raw(" ".repeat(sp)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), ba);
}

fn render_fullscreen_editor(
    model: &mut Model,
    frame: &mut Frame,
    area: Rect,
    title: &str,
    t: &Theme,
) {
    let AppMode::Editor { editor, .. } = &mut model.mode else {
        return;
    };
    // Render via the vendored textarea widget (wrapped-line viewport,
    // selection, scrollbar) inside the title block. Block first so the
    // textarea never paints over the borders.
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(format!(" {title} "))
            .border_style(Style::new().fg(t.border_muted)),
        area,
    );
    let inner = area.inner(ratatui::layout::Margin::new(1, 1));
    frame.render_widget_ref(editor.textarea(), inner);
    if let Some((x, y)) = editor.textarea().cursor_pos(inner) {
        model.cursor_pos = Some((inner.x + x, inner.y + y));
        frame.set_cursor_position((inner.x + x, inner.y + y));
    }
}

/// Paste normalization for the single-line login input (match TS
/// `Input.handlePaste`): strip CR/LF and expand tabs.
#[must_use]
pub fn normalize_secret_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' => {}
            '\t' => out.push_str("    "),
            _ => out.push(c),
        }
    }
    out
}

/// Login input dialog (`AppMode::Secret`). Mirrors the original
/// `LoginDialogComponent.showPrompt` for API keys:
///
/// ```text
/// ┌──────────────────────────────────────────────┐
///  Login to Anthropic
///
///  Enter Anthropic API key
///  > <input>
///  (escape/ctrl+c to cancel, enter to submit)
/// └──────────────────────────────────────────────┘
/// ```
fn panel_height(panel: &PanelState) -> u16 {
    let mut height = 2; // borders
    height += 1; // title
    height += panel.details.len();
    if panel.error.is_some() {
        height += 1;
    }
    height += 1; // spacer
    height += if panel.items.is_empty() {
        1
    } else {
        panel.items.len().min(12)
    };
    if panel.footer.is_some() {
        height += 1;
    }
    if panel.input.is_some() {
        height += 1;
    }
    (height as u16).max(7)
}

fn render_panel(
    panel: &PanelState,
    cursor_pos: &mut Option<(u16, u16)>,
    frame: &mut Frame,
    rect: Rect,
    t: &Theme,
) {
    frame.render_widget(Clear, rect);
    // TS `DynamicBorder`: only a top and bottom accent rule, no side borders.
    frame.render_widget(
        Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_type(BorderType::Plain)
            .border_style(Style::new().fg(t.accent)),
        rect,
    );
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        panel.title.clone(),
        Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
    )));
    for detail in &panel.details {
        lines.push(Line::from(Span::styled(
            detail.clone(),
            Style::new().fg(t.muted),
        )));
    }
    if let Some(error) = &panel.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::new().fg(t.error),
        )));
    }
    lines.push(Line::from(""));
    if panel.items.is_empty() {
        lines.push(Line::from(Span::styled(
            panel
                .empty
                .clone()
                .unwrap_or_else(|| "Nothing to show.".to_string()),
            Style::new().fg(t.muted),
        )));
    } else {
        let max_visible = 12usize;
        let start = if panel.selected >= max_visible {
            panel.selected + 1 - max_visible
        } else {
            0
        };
        let label_width = panel
            .items
            .iter()
            .map(|item| item.label.chars().count())
            .max()
            .unwrap_or(0);
        for (index, item) in panel.items.iter().enumerate().skip(start).take(max_visible) {
            let selected = index == panel.selected;
            let mut spans = vec![Span::styled(
                if selected { "→ " } else { "  " }.to_string(),
                Style::new().fg(if selected { t.accent } else { t.dim }),
            )];
            spans.push(Span::styled(
                format!("{:<label_width$}", item.label),
                Style::new()
                    .fg(if selected { t.accent } else { t.text })
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            if let Some(description) = &item.description {
                if !description.is_empty() {
                    spans.push(Span::styled(
                        format!(" {description}"),
                        Style::new().fg(t.muted),
                    ));
                }
            }
            lines.push(Line::from(spans));
        }
    }
    let mut input_line = None;
    if let Some(footer) = &panel.footer {
        lines.push(Line::from(Span::styled(
            footer.clone(),
            Style::new().fg(t.dim),
        )));
    }
    if let Some(input) = &panel.input {
        input_line = Some(lines.len());
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", input.label), Style::new().fg(t.muted)),
            Span::styled(format!("> {}", input.value), Style::new().fg(t.text)),
        ]));
    }
    let inner = rect.inner(ratatui::layout::Margin::new(1, 1));
    frame.render_widget(Paragraph::new(lines), inner);
    if let (Some(input), Some(line_index)) = (&panel.input, input_line) {
        let x = inner.x.saturating_add(
            input.label.chars().count() as u16 + 3 + input.value.chars().count() as u16,
        );
        let y = inner.y.saturating_add(line_index as u16);
        *cursor_pos = Some((x, y));
        frame.set_cursor_position((x, y));
    }
}

fn render_secret_input(model: &Model, frame: &mut Frame, rect: Rect, t: &Theme) {
    let AppMode::Secret {
        title,
        message,
        value,
    } = &model.mode
    else {
        return;
    };
    let input_line = format!("> {value}");
    let hint = "(escape/ctrl+c to cancel, enter to submit)";
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(t.border_muted)),
        rect,
    );
    let lines = vec![
        Line::from(Span::styled(
            title.clone(),
            Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(message.clone(), Style::new().fg(t.text))),
        Line::from(Span::styled(input_line, Style::new().fg(t.text))),
        Line::from(Span::styled(hint, Style::new().fg(t.dim))),
    ];
    let inner = rect.inner(ratatui::layout::Margin::new(1, 1));
    frame.render_widget(Paragraph::new(lines), inner);
}

// ============================================================================
// Main loop
// ============================================================================

/// Simple alt-screen event loop (ratatui draws into the alternate screen
/// buffer): render the model, then process keys until quit. `terminal` must
/// already be started (`Terminal::start`).
pub async fn run(
    mut model: Model,
    mut terminal: crate::terminal::Terminal,
    mut input_rx: tokio::sync::mpsc::UnboundedReceiver<crate::terminal::InputEvent>,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::terminal::InputEvent;
    use tokio::time::{sleep, Duration};
    // 行级差分渲染（对齐 TS TuiAltScreen.doRender）：整行比较、整行重写，
    // 只在首帧/尺寸变化时全量清屏重绘——不依赖 cell 级 diff 对终端的保真度。
    let mut line_screen = crate::line_screen::LineScreen::new();
    loop {
        let mut frame = terminal.ratatui_terminal().get_frame();
        let area = frame.area();
        view(&mut model, &mut frame);
        let cursor = model.cursor_pos.take();
        let lines = crate::line_screen::buffer_to_lines(frame.buffer_mut());
        line_screen.render(&lines, cursor, area.width, area.height)?;
        terminal.ratatui_terminal().swap_buffers();
        tokio::select! {
            Some(input) = input_rx.recv() => {
                let msg = match input {
                    InputEvent::Key(key) => Msg::Key(key),
                    InputEvent::Mouse(mouse) => Msg::Mouse(mouse),
                    InputEvent::FocusLost => Msg::FocusLost,
                    InputEvent::Paste(text) => Msg::Paste(text),
                    InputEvent::ScrollUp(lines) => Msg::ScrollUp(lines),
                    InputEvent::ScrollDown(lines) => Msg::ScrollDown(lines),
                    InputEvent::Resize(w, h) => Msg::Resize(w, h),
                    InputEvent::Closed => return Ok(()),
                };
                let cmds = update(&mut model, msg);
                for cmd in cmds {
                    if matches!(cmd, Cmd::Quit) {
                        return Ok(());
                    }
                }
            }
            _ = sleep(Duration::from_millis(50)) => {
                model.selection_auto_scroll();
            }
        }
    }
}

#[cfg(test)]
mod completion_ranking_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::components::completer::CompletionCommand;

    fn commands() -> Vec<CompletionCommand> {
        vec![
            CompletionCommand::new("skill:deep-research", "Multi-agent deep research"),
            CompletionCommand::new("skill:research-idea", "Refine a raw idea"),
            CompletionCommand::new("skill:to-sidecar", "Route work to a sidecar"),
            CompletionCommand::new("model", "Select the active model"),
        ]
    }

    fn names(query: &str) -> Vec<String> {
        slash_completion_items(&commands(), query)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    /// Skills rank by their bare name, so the Pi-owned prefix does not
    /// dominate the match (TS #9120).
    #[test]
    fn skill_commands_rank_by_bare_name() {
        let ranked = names("idea");
        assert!(
            ranked.contains(&"skill:research-idea".to_string()),
            "the matching skill is offered: {ranked:?}"
        );
        // `skill:deep-research` only matches through the prefix, so a query
        // that never spells it must not rank it.
        assert_eq!(
            ranked.first().map(String::as_str),
            Some("skill:research-idea"),
            "the best match comes first: {ranked:?}"
        );
        assert!(
            !ranked.contains(&"skill:deep-research".to_string()),
            "the prefix must not create a false match: {ranked:?}"
        );
    }

    /// A query that spells the prefix still matches the full name.
    #[test]
    fn explicit_skill_prefix_still_matches() {
        let ranked = names("skill:idea");
        assert!(
            ranked.contains(&"skill:research-idea".to_string()),
            "{ranked:?}"
        );
    }

    /// Non-skill commands are unaffected.
    #[test]
    fn plain_commands_still_match_their_names() {
        assert!(names("model").contains(&"model".to_string()));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use crate::theme;

    // ============================================================
    // Edit tool diff parsing (TS `parseDiffLine` / `renderDiff`)
    // ============================================================

    #[test]
    fn parse_diff_line_handles_padded_line_numbers() {
        // `+123 content` / `-123 content` / ` 123 content` (generateDiffString
        // pads line numbers to equal width).
        assert_eq!(
            parse_diff_line("+123 abc"),
            Some(('+', "123".into(), "abc"))
        );
        assert_eq!(
            parse_diff_line("-123 abc"),
            Some(('-', "123".into(), "abc"))
        );
        assert_eq!(
            parse_diff_line(" 123 abc"),
            Some((' ', "123".into(), "abc"))
        );
        // Wide padding (3-digit padStart) is kept verbatim.
        assert_eq!(
            parse_diff_line("-  1 abc"),
            Some(('-', "  1".into(), "abc"))
        );
        // Line number may be missing (`- content`).
        assert_eq!(parse_diff_line("- abc"), Some(('-', String::new(), "abc")));
        // Content may be empty (` ` context line).
        assert_eq!(parse_diff_line(" 123 "), Some((' ', "123".into(), "")));
    }

    #[test]
    fn parse_diff_line_rejects_non_diff_lines() {
        // `+foo` has no separator whitespace after the number run.
        assert_eq!(parse_diff_line("+foo"), None);
        assert_eq!(parse_diff_line("plain text"), None);
        assert_eq!(parse_diff_line("--- a/foo"), None);
        assert_eq!(parse_diff_line("@@ -1,2 +1,2 @@"), None);
        assert_eq!(parse_diff_line(""), None);
    }

    #[test]
    fn replace_tabs_renders_three_spaces() {
        assert_eq!(replace_tabs("a\tb"), "a   b");
        assert_eq!(replace_tabs("no tabs"), "no tabs");
    }

    #[test]
    fn intra_line_spans_highlight_changed_words() {
        // "hello world" → "hello rust": only "rust" is inverted; "hello "
        // is plain (equal part).
        let (removed, added) = intra_line_spans(
            "hello world",
            "hello rust",
            Style::new().fg(theme::Theme::default().diff_removed),
            Style::new().fg(theme::Theme::default().diff_added),
        );
        let text = |s: &[Span]| s.iter().map(|sp| sp.content.as_ref()).collect::<String>();
        assert_eq!(text(&removed), "hello world");
        assert_eq!(text(&added), "hello rust");
        // The changed token carries the REVERSED modifier; the equal prefix does not.
        let inverted = |s: &[Span]| {
            s.iter()
                .filter(|sp| sp.style.add_modifier.contains(Modifier::REVERSED))
                .map(|sp| sp.content.as_ref())
                .collect::<String>()
        };
        assert_eq!(
            inverted(&removed),
            "world",
            "changed removed token inverted"
        );
        assert_eq!(inverted(&added), "rust", "changed added token inverted");
        // Leading whitespace of the first changed token stays plain (TS strips it).
        let (removed, _) = intra_line_spans(
            "  foo",
            "  bar",
            Style::new().fg(theme::Theme::default().diff_removed),
            Style::new().fg(theme::Theme::default().diff_added),
        );
        assert_eq!(text(&removed), "  foo");
        assert_eq!(inverted(&removed), "foo", "indentation not highlighted");
    }

    /// Messages must route their text through the markdown pipeline, so
    /// markdown syntax is parsed (emphasis markers stripped) and semantic
    /// spans carry the corresponding style.
    #[test]
    fn messages_render_through_markdown_pipeline() {
        let mut model = Model::new(120, 80);
        update(
            &mut model,
            Msg::NewMessage(
                "assistant".into(),
                "# Title\n\nSome **bold** and `code`.\n".into(),
            ),
        );
        let lines = model.messages[0].md.render(80).to_vec();
        let spans: Vec<_> = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        let plain: String = spans.concat();
        // Heading text present, but the `# ` marker is gone (parsed).
        assert!(plain.contains("Title"), "heading rendered: {plain}");
        assert!(
            !plain.contains("# Title"),
            "heading marker must be parsed out"
        );
        // Bold emphasis parsed: asterisks removed, text present.
        assert!(plain.contains("bold"), "bold text present: {plain}");
        assert!(!plain.contains("**"), "emphasis markers must be parsed out");
        // Inline code present.
        assert!(plain.contains("code"), "inline code present: {plain}");

        // The bold span must carry the bold modifier (styled output).
        assert!(
            lines.iter().flat_map(|l| l.spans.iter()).any(|s| {
                s.content.contains("bold") && s.style.add_modifier.contains(Modifier::BOLD)
            }),
            "bold span should be styled BOLD: {lines:?}"
        );
    }

    /// Streaming deltas must be fed into the per-message markdown renderer,
    /// so a reply split into `NewMessage` + `StreamText` deltas still renders
    /// as one parsed markdown document.
    /// Streaming thinking deltas accumulate in the assistant row's thinking
    /// renderer (TS `thinking_delta` → AssistantMessageComponent), and a
    /// terminal MessageEnd with empty thinking must not erase streamed text.
    #[test]
    fn streaming_thinking_deltas_render_and_survive_empty_message_end() {
        let mut model = Model::new(100, 30);
        model.show_header = false;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), String::new()),
        );
        update(&mut model, Msg::StreamThinking("Let me ".into()));
        update(&mut model, Msg::StreamThinking("think **hard**".into()));
        assert_eq!(model.messages[0].thinking, "Let me think **hard**");
        let screen = render_text(&mut model, 100, 30);
        assert!(
            screen.contains("Let me think hard"),
            "thinking streamed: {screen:?}"
        );

        update(
            &mut model,
            Msg::MessageEnd {
                text: "answer".into(),
                thinking: String::new(),
                stop_reason: None,
                error_message: None,
            },
        );
        assert_eq!(
            model.messages[0].thinking, "Let me think **hard**",
            "empty terminal thinking keeps the streamed content"
        );
    }

    /// Ctrl+T (`app.thinking.toggle` / `hideThinkingBlock`): hidden blocks
    /// render the collapsed `Thinking...` label instead of their content.
    #[test]
    fn hidden_thinking_renders_collapsed_label_and_restores() {
        let mut model = Model::new(100, 30);
        model.show_header = false;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "answer".into()),
        );
        update(&mut model, Msg::StreamThinking("private reasoning".into()));

        let visible = render_text(&mut model, 100, 30);
        assert!(visible.contains("private reasoning"), "{visible:?}");

        update(&mut model, Msg::SetHideThinking(true));
        let hidden = render_text(&mut model, 100, 30);
        assert!(
            hidden.contains("Thinking..."),
            "collapsed label: {hidden:?}"
        );
        assert!(
            !hidden.contains("private reasoning"),
            "hidden thinking content must not render: {hidden:?}"
        );

        update(&mut model, Msg::SetHideThinking(false));
        let restored = render_text(&mut model, 100, 30);
        assert!(restored.contains("private reasoning"), "{restored:?}");
    }

    #[test]
    fn streaming_deltas_feed_the_markdown_pipeline() {
        let mut model = Model::new(120, 80);
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "Hello".into()),
        );
        update(&mut model, Msg::StreamText(" **world**".into()));
        assert_eq!(model.messages[0].text, "Hello **world**");

        let lines = model.messages[0].md.render(80).to_vec();
        let plain: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(plain.contains("Hello"), "initial text present: {plain}");
        assert!(plain.contains("world"), "streamed delta present: {plain}");
        assert!(!plain.contains("**"), "streamed emphasis parsed: {plain}");
    }

    /// Tool rows are keyed by call id, so two calls of the same tool never
    /// corrupt each other: output/state updates hit exactly the row they
    /// belong to (regression: rows used to be matched by name, so a second
    /// `bash` stole the first one's ToolEnd/output).
    #[test]
    fn same_name_tools_keep_independent_state_and_output() {
        let mut model = Model::new(120, 80);
        // First bash: streams two snapshots, then finishes.
        update(
            &mut model,
            Msg::ToolStart("tc-1".into(), "bash".into(), String::new()),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "step1\n".into()),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "step1\nstep2\n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-1".into(), "bash".into(), false),
        );
        // Second bash call starts while the first one's row exists.
        update(
            &mut model,
            Msg::ToolStart("tc-2".into(), "bash".into(), String::new()),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-2".into(), "bash".into(), "other\n".into()),
        );

        let first = model
            .active_tools
            .iter()
            .find(|t| t.call_id == "tc-1")
            .expect("first");
        let second = model
            .active_tools
            .iter()
            .find(|t| t.call_id == "tc-2")
            .expect("second");
        // First bash: Done, snapshot replaced (no duplication), second untouched.
        assert!(
            matches!(first.state, ToolCallState::Done),
            "first bash done"
        );
        assert_eq!(
            first.output, "step1\nstep2\n",
            "first output is the last snapshot, not doubled"
        );
        assert!(
            matches!(second.state, ToolCallState::Running),
            "second bash still running"
        );
        assert_eq!(
            second.output, "other\n",
            "second output lands on its own row"
        );
    }

    /// `hydrate_transcript` rebuilds restored history in order (assistant
    /// message before its tool row, result matched by `call_id`) and clears
    /// any pre-existing live state first.
    #[test]
    fn hydrate_transcript_rebuilds_history_in_order() {
        let mut model = Model::new(120, 80);
        // Pre-existing live state must be cleared by hydration.
        update(&mut model, Msg::NewMessage("user".into(), "stale".into()));

        model.hydrate_transcript(&[
            TranscriptItem::Message {
                role: "user".into(),
                text: "hello".into(),
                thinking: String::new(),
                stop_reason: None,
                error_message: None,
            },
            TranscriptItem::Message {
                role: "assistant".into(),
                text: "hi".into(),
                thinking: "weighing".into(),
                stop_reason: Some(StopReason::Length),
                error_message: None,
            },
            TranscriptItem::ToolStart {
                call_id: "tc-1".into(),
                name: "bash".into(),
                args: "{}".into(),
            },
            TranscriptItem::ToolResult {
                call_id: "tc-1".into(),
                is_error: false,
                output: "file.txt\n".into(),
                truncation: Some(ToolTruncation {
                    truncated: true,
                    output_lines: 1,
                    total_lines: 5,
                    ..ToolTruncation::default()
                }),
                details: None,
            },
        ]);

        assert_eq!(
            model.messages.len(),
            2,
            "stale message cleared, two restored"
        );
        assert_eq!(model.messages[0].role, "user");
        assert_eq!(model.messages[0].text, "hello");
        assert_eq!(model.messages[1].text, "hi");
        assert_eq!(model.messages[1].thinking, "weighing");
        assert_eq!(model.messages[1].stop_reason, Some(StopReason::Length));

        let tool = model
            .active_tools
            .iter()
            .find(|t| t.call_id == "tc-1")
            .expect("tool row restored");
        assert!(
            matches!(tool.state, ToolCallState::Done),
            "result marks the row done"
        );
        assert_eq!(tool.output, "file.txt\n");
        assert_eq!(tool.truncation.as_ref().map(|t| t.total_lines), Some(5));
        // The assistant message block precedes its tool row in the shared id
        // sequence, so the transcript interleaves them like a live run.
        assert!(
            model.messages[1].id < tool.id,
            "assistant before its tool row"
        );
    }

    /// TS tool-output preview: a tool with more than `FALLBACK_PREVIEW_LINES`
    /// (10) output lines renders the first 10 plus the TS hint
    /// `... (N more lines, ctrl+o to expand)`; Ctrl+O (app.tools.expand)
    /// renders the full output with no hint.
    #[test]
    fn tool_output_previews_10_lines_and_expands() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        let output: String = (1..=14).map(|i| format!("line{i}\n")).collect();
        // Tool without a registered renderer → TS fallback path.
        update(
            &mut model,
            Msg::ToolStart("tc-1".into(), "search".into(), String::new()),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-1".into(), "search".into(), output.clone()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-1".into(), "search".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // The finished tool renders as a full box (never a one-row fold).
        // Locate by the tool box background (header text can contain the
        // same letters); the finished tool uses the success background.
        let title_row = (0..20)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_SUCCESS_BG && buf[(1, y)].symbol() == "s")
            .expect("tool title");

        assert!(
            buf[(1, title_row)].modifier.contains(Modifier::BOLD),
            "title bold"
        );
        // First 10 output lines visible (box rows: col 0 = padding, col 1
        // = first char — plain toolOutput color, no prefix).
        assert_eq!(buf[(1, title_row + 1)].symbol(), "l", "output line 1");
        let tenth = title_row + 10;
        assert_eq!(buf[(1, tenth)].symbol(), "l", "output line 10");
        // Hint row (TS): `... (4 more lines, ctrl+o to expand)` — muted
        // text, dim key.
        assert_eq!(buf[(1, tenth + 1)].symbol(), ".", "hint ellipsis start");
        assert_eq!(buf[(1, tenth + 1)].fg, theme::MUTED, "hint muted");
        assert_eq!(buf[(2, tenth + 1)].symbol(), ".", "hint ellipsis");
        assert_eq!(buf[(3, tenth + 1)].symbol(), ".", "hint ellipsis");
        assert_eq!(buf[(5, tenth + 1)].symbol(), "(", "hint paren");
        assert_eq!(buf[(6, tenth + 1)].symbol(), "4", "hint remaining count");
        assert_eq!(buf[(20, tenth + 1)].symbol(), "c", "hint key ctrl+o");
        assert_eq!(buf[(20, tenth + 1)].fg, theme::DIM, "hint key dim");
        assert_eq!(buf[(27, tenth + 1)].symbol(), "t", "hint to expand");
        assert_eq!(buf[(36, tenth + 1)].symbol(), ")", "hint closes");

        // Ctrl+O expands: full output (line 14 visible), no hint row.
        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..24)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_SUCCESS_BG && buf[(1, y)].symbol() == "s")
            .expect("title after expand");
        assert_eq!(
            buf[(1, title_row + 14)].symbol(),
            "l",
            "output line 14 after expand"
        );
        assert_ne!(
            buf[(1, title_row + 15)].symbol(),
            ".",
            "no hint after expand"
        );
    }

    /// TS original renders every message in full (no folding/truncation) —
    /// the transcript scrolls instead of collapsing long content.
    #[test]
    fn long_messages_render_in_full() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 40);
        model.context_usage_known = true;
        // Blank-line-separated rows: markdown renders each row as its own
        // line (adjacent lines merge into one paragraph — TS Markdown
        // behaves the same).
        let long: String = (1..=60).map(|i| format!("row{i}\n\n")).collect();
        update(&mut model, Msg::NewMessage("assistant".into(), long));

        let mut terminal = RatTerminal::new(TestBackend::new(100, 40)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // The block is never truncated: the first line's second char is at
        // col 1 (assistant text has no box padding).
        let first_row = (0..30)
            .find(|&y| buf[(0, y)].symbol() == "r")
            .expect("first line");
        assert_eq!(buf[(1, first_row)].symbol(), "o", "row1 second char");
        // No fold/truncation hint anywhere: every row of the message is in
        // the layout (scrolling reveals the rest).
        assert_eq!(
            model.messages[0].md.render(88).len(),
            119,
            "60 rows + 59 blank separators"
        );
        for y in 0..30u16 {
            let row: String = (0..100u16)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect();
            assert!(
                !row.contains("more"),
                "no truncation hint on row {y}: {row}"
            );
        }
    }

    /// The input editor layout wraps by display column (CJK = 2) and
    /// reports the cursor row/col matching the byte offset. At width 6,
    /// "aaaa bbbb cccc" wraps to ["aaaa b", "bbbb c", "cc"].
    #[test]
    fn input_layout_tracks_cursor_across_wrapped_rows() {
        let mut input = Input::new();
        input.insert_str("aaaa bbbb cccc");
        let (rows, row, col) = input_layout_rows(&input, 6);
        assert_eq!(rows.len(), 3, "three wrapped rows: {rows:?}");
        assert_eq!((row, col), (2, 2), "cursor at end of the buffer (last row)");

        // Move the cursor to byte offset 4: row 0, column 4.
        input.move_home();
        for _ in 0..4 {
            input.move_right();
        }
        let (rows, row, col) = input_layout_rows(&input, 6);
        assert_eq!(rows.len(), 3);
        assert_eq!((row, col), (0, 4), "cursor in the first row");
        assert_eq!(rows[0], "aaaa b", "greedy per-column wrap");
    }

    /// Render a small transcript through `view` into a test buffer and
    /// assert the TS-original layout pixels: the user message is a
    /// full-width `userMessageBg` box with a pad row above and below, the
    /// running tool call is a `toolPendingBg` box with the bold title, the
    /// editor draws `─` borders in `borderMuted`, and the footer right-
    /// aligns the model name. Guards the restyle against regressions.
    #[test]
    fn view_renders_ts_style_boxes_border_and_footer() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.model_name = "mock-model".into();
        model.cwd = "/tmp".into();
        model.context_usage_pct = 42.0;
        model.context_usage_known = true;
        update(&mut model, Msg::NewMessage("user".into(), "hello".into()));
        update(
            &mut model,
            Msg::ToolStart("tc-bash".into(), "read".into(), String::new()),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-bash".into(), "read".into(), "done\n".into()),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // ── Dock: status (2) + editor (3) + footer (2) at the bottom. ──
        // Editor borders are `─` in borderMuted.
        // Find the editor borders dynamically: the bottom-most full-width
        // `─` line in borderMuted is the editor's bottom border (the footer
        // below it never draws `─`); the top border sits two rows above.
        let bottom_border = (0..30)
            .rev()
            .find(|&y| {
                buf[(50, y)].symbol() == "─"
                    && buf[(50, y)].fg == theme::BORDER_MUTED
                    && buf[(0, y)].symbol() == "─"
            })
            .expect("editor bottom border");
        let top_border = bottom_border - 2;
        assert_eq!(buf[(50, top_border)].symbol(), "─", "editor top border");
        assert_eq!(
            buf[(50, top_border)].fg,
            theme::BORDER_MUTED,
            "editor border color"
        );

        // ── Footer: line 2 right-aligns the model name. ──
        // Scan the row backwards to the start of the right-aligned label.
        let mut model_col = 0u16;
        for x in (0..100).rev() {
            if buf[(x, 29)].symbol() != " " {
                model_col = x.saturating_sub("mock-model".len() as u16 - 1);
                break;
            }
        }
        assert_eq!(
            buf[(model_col, 29)].symbol(),
            "m",
            "model right-aligned in footer line 2"
        );
        assert_eq!(buf[(0, 29)].symbol(), "4", "context % on the footer left");

        // ── User message box (bottom-up: it sits above the tool). ──
        let hello_row = (0..24)
            .find(|&y| buf[(1, y)].symbol() == "h")
            .expect("user row");
        assert_eq!(
            buf[(1, hello_row)].bg,
            theme::USER_MESSAGE_BG,
            "user text on userMessageBg"
        );
        assert_eq!(
            buf[(1, hello_row - 1)].bg,
            theme::USER_MESSAGE_BG,
            "box top padding"
        );
        assert_eq!(
            buf[(1, hello_row + 1)].bg,
            theme::USER_MESSAGE_BG,
            "box bottom padding"
        );

        // ── Tool box: running → toolPendingBg with the bold title. ──
        let tool_row = (0..24)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_PENDING_BG && buf[(1, y)].symbol() == "r")
            .expect("tool title row");
        assert_eq!(
            buf[(1, tool_row)].bg,
            theme::TOOL_PENDING_BG,
            "running tool uses toolPendingBg"
        );
        assert!(
            buf[(1, tool_row)].modifier.contains(Modifier::BOLD),
            "tool title bold"
        );
        assert_eq!(
            buf[(1, tool_row + 1)].bg,
            theme::TOOL_PENDING_BG,
            "tool box pad"
        );
    }

    /// The slash-command menu renders TS-style (the original SelectList):
    /// inline rows inside the editor — no border/title/background, `→ `
    /// accent prefix on the selected row, accent selected text, muted
    /// descriptions in an aligned column, and a `(n/m)` scroll row when
    /// the list scrolls.
    #[test]
    fn slash_menu_renders_ts_style_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.model_name = "mock-model".into();
        model.completer.set_commands(vec![
            crate::components::CompletionCommand::new("model", "Select model (opens selector UI)")
                .with_argument_hint("<provider/model>"),
            crate::components::CompletionCommand::new("new", "Start a new session"),
            crate::components::CompletionCommand::new("name", "Set session display name"),
            crate::components::CompletionCommand::new(
                "reload",
                "Reload keybindings, extensions, skills, prompts, themes, and context files",
            ),
            crate::components::CompletionCommand::new("quit", "Quit Pi"),
            crate::components::CompletionCommand::new("help", "Show commands"),
        ]);
        model
            .completer
            .begin(crate::components::CompletionTrigger::Slash, "/", "");
        model.completer.apply_results(
            1,
            vec![
                CompletionItem::new(
                    "model",
                    "model",
                    "<provider/model> — Select model (opens selector UI)",
                ),
                CompletionItem::new("new", "new", "Start a new session"),
                CompletionItem::new("name", "name", "Set session display name"),
                CompletionItem::new(
                    "reload",
                    "reload",
                    "Reload keybindings, extensions, skills, prompts, themes, and context files",
                ),
                CompletionItem::new("quit", "quit", "Quit Pi"),
                CompletionItem::new("help", "help", "Show commands"),
            ],
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // The menu renders below the editor's bottom border (TS order):
        // find the first menu row (the `→ ` prefix of the selected item).
        let menu_row = (0..30)
            .find(|&y| buf[(0, y)].symbol() == "\u{2192}")
            .expect("menu row");
        // Selected row: the whole line (`→ model` + description) is accent
        // (TS `selectedText` wraps prefix + label + spacing + description).
        assert_eq!(
            buf[(0, menu_row)].symbol(),
            "\u{2192}",
            "accent arrow prefix"
        );
        assert_eq!(buf[(0, menu_row)].fg, theme::ACCENT, "arrow in accent");
        assert_eq!(
            buf[(2, menu_row)].symbol(),
            "m",
            "label follows the prefix (name, no slash)"
        );
        assert_eq!(
            buf[(2, menu_row)].fg,
            theme::ACCENT,
            "selected label in accent"
        );
        // Description in accent (selected line), aligned after the primary
        // column (widest label `reload` = 6 + 2 gap, clamped up to min 12).
        let desc_col = 2 + 12;
        assert_eq!(
            buf[(desc_col, menu_row)].symbol(),
            "<",
            "hint folded into description"
        );
        assert_eq!(
            buf[(desc_col, menu_row)].fg,
            theme::ACCENT,
            "selected description in accent"
        );
        // Unselected row: two-space prefix, default text color, muted
        // description in the aligned column.
        let next_row = menu_row + 1;
        assert_eq!(
            buf[(0, next_row)].symbol(),
            " ",
            "unselected prefix is spaces"
        );
        assert_eq!(buf[(2, next_row)].symbol(), "n", "unselected label");
        assert_eq!(
            buf[(2, next_row)].fg,
            theme::TEXT,
            "unselected label in text color"
        );
        assert_eq!(
            buf[(desc_col, next_row)].symbol(),
            "S",
            "unselected description column"
        );
        assert_eq!(
            buf[(desc_col, next_row)].fg,
            theme::MUTED,
            "unselected description muted"
        );
        // Scroll info row `(1/6)` in muted (6 items, 5 visible).
        let scroll_row = menu_row + 5;
        assert_eq!(buf[(2, scroll_row)].symbol(), "(", "scroll info row");
        assert_eq!(buf[(2, scroll_row)].fg, theme::MUTED, "scroll info muted");
        // The editor top border is above the input, and the bottom border
        // sits between the input and the menu (menu below the box).
        assert_eq!(
            buf[(50, menu_row - 3)].symbol(),
            "\u{2500}",
            "editor top border above input"
        );
        assert_eq!(
            buf[(50, menu_row - 1)].symbol(),
            "\u{2500}",
            "editor bottom border above menu"
        );
    }

    /// Regression: once the completion window scrolls (`start > 0`), the
    /// visible window must render from the TOP of the menu area. A previous
    /// port used the absolute item index as the row offset, so scrolling to
    /// the next page left blank rows up top and clipped the last item under
    /// the `(n/m)` scroll row (TS `SelectList::render` pushes lines from the
    /// window start).
    #[test]
    fn slash_menu_scrolls_without_blank_top_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.model_name = "mock-model".into();
        model.completer.set_commands(vec![
            crate::components::CompletionCommand::new("model", "Select model (opens selector UI)")
                .with_argument_hint("<provider/model>"),
            crate::components::CompletionCommand::new("new", "Start a new session"),
            crate::components::CompletionCommand::new("name", "Set session display name"),
            crate::components::CompletionCommand::new("reload", "Reload extensions"),
            crate::components::CompletionCommand::new("quit", "Quit Pi"),
            crate::components::CompletionCommand::new("help", "Show commands"),
        ]);
        model
            .completer
            .begin(crate::components::CompletionTrigger::Slash, "/", "");
        model.completer.apply_results(
            1,
            vec![
                CompletionItem::new(
                    "model",
                    "model",
                    "<provider/model> — Select model (opens selector UI)",
                ),
                CompletionItem::new("new", "new", "Start a new session"),
                CompletionItem::new("name", "name", "Set session display name"),
                CompletionItem::new("reload", "reload", "Reload extensions"),
                CompletionItem::new("quit", "quit", "Quit Pi"),
                CompletionItem::new("help", "help", "Show commands"),
            ],
        );
        // Move the selection into the scrolled part of the window
        // (6 items, 5 visible -> start index becomes 1).
        for _ in 0..3 {
            model.completer.next();
        }

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Anchor to the editor top border; the input occupies one content
        // row and the bottom border follows it, so the completion window
        // starts three rows below the top border (menu below the box).
        let editor_top = (0..30)
            .find(|&y| buf[(50, y)].symbol() == "\u{2500}")
            .expect("editor top border");
        let window_top = editor_top + 3;

        // After scrolling, the first visible item is `new` (index 1) at the
        // very top of the window — no blank row above it.
        assert_eq!(
            buf[(2, window_top)].symbol(),
            "n",
            "top row is first visible item"
        );
        assert_eq!(buf[(3, window_top)].symbol(), "e", "top item is new");
        assert_eq!(buf[(4, window_top)].symbol(), "w", "top item is new");
        assert_eq!(
            buf[(0, window_top)].symbol(),
            " ",
            "top row unselected prefix"
        );
        assert_eq!(
            buf[(2, window_top)].fg,
            theme::TEXT,
            "top item is not the selection"
        );
        // The selected item (`reload`, index 3) is 2 rows down in the window.
        let sel_row = window_top + 2;
        assert_eq!(
            buf[(0, sel_row)].symbol(),
            "\u{2192}",
            "selected item arrow"
        );
        assert_eq!(
            buf[(0, sel_row)].fg,
            theme::ACCENT,
            "selected arrow in accent"
        );
        assert_eq!(buf[(2, sel_row)].symbol(), "r", "selected label present");
        assert_eq!(buf[(3, sel_row)].symbol(), "e", "selected item is reload");
        // The fifth visible item (`help`, index 5) sits at window row 4 and
        // is followed by the `(n/m)` scroll row at row 5 — it must not be
        // clipped or overwritten.
        let last_item_row = window_top + 4;
        assert_eq!(
            buf[(2, last_item_row)].symbol(),
            "h",
            "last visible item rendered"
        );
        assert_eq!(
            buf[(3, last_item_row)].symbol(),
            "e",
            "last visible item is help"
        );
        let scroll_row = window_top + 5;
        assert_eq!(
            buf[(2, scroll_row)].symbol(),
            "(",
            "scroll info row after items"
        );
    }

    /// TS `SelectList` 的 slash 布局把主列宽下限钳到 12（短命令的描述也
    /// 对齐到第 14 列），且截断不补省略号（`truncateToWidth(x, w, "")`）。
    /// 旧实现主列宽从 1 起、截断补 `...`，两者都会让菜单看起来和原版不同。
    #[test]
    fn slash_menu_primary_column_min_and_no_ellipsis() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut completer = crate::components::Completer::new();
        completer.begin(crate::components::CompletionTrigger::Slash, "/", "");
        completer.apply_results(
            1,
            vec![
                CompletionItem::new("a", "a", "first"),
                CompletionItem::new("bb", "bb", "second"),
                CompletionItem::new("long", "x".repeat(40), "desc"),
            ],
        );
        let mut terminal = RatTerminal::new(TestBackend::new(80, 4)).expect("backend");
        let theme = crate::theme::Theme::default();
        terminal
            .draw(|f| completer.render_rows(f, f.area(), &theme))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Primary column width = 32 (widest `x`*40 + 2 clamped to max 32).
        // The long label is truncated to 30 chars with NO ellipsis: col 32 is
        // the spacing gap before the description, not part of a `...`.
        assert_eq!(buf[(31, 2)].symbol(), "x", "long label kept to width 30");
        assert_eq!(
            buf[(32, 2)].symbol(),
            " ",
            "gap after truncated label, no ellipsis"
        );
        let dots = (0..40).any(|x| buf[(x, 2)].symbol() == ".");
        assert!(!dots, "truncation must not append an ellipsis");

        // Short-label list: slash layout clamps the primary column UP to 12,
        // so the description aligns at column 14 (TS select-list.test.ts).
        let mut short = crate::components::Completer::new();
        short.begin(crate::components::CompletionTrigger::Slash, "/", "");
        short.apply_results(
            1,
            vec![
                CompletionItem::new("a", "a", "first"),
                CompletionItem::new("bb", "bb", "second"),
            ],
        );
        let mut terminal = RatTerminal::new(TestBackend::new(80, 2)).expect("backend");
        terminal
            .draw(|f| short.render_rows(f, f.area(), &theme))
            .expect("draw");
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(14, 0)].symbol(),
            "f",
            "min primary column 12 -> desc at col 14"
        );
        assert_eq!(buf[(14, 1)].symbol(), "s", "descriptions aligned at col 14");
    }

    /// Tab 应用选中补全（对齐 TS `tui.input.tab`）：Tab 不是"下一个"，
    /// 而是把选中项插进输入框并关闭弹窗；Down 才是"下一个"。
    #[test]
    fn tab_applies_selected_completion() {
        let mut model = Model::new(100, 30);
        model
            .completer
            .set_commands(vec![crate::components::CompletionCommand::new(
                "new",
                "Start a new session",
            )]);
        model.input.set_value("/n");
        model.completer.begin(CompletionTrigger::Slash, "/n", "n");
        model.completer.apply_results(
            1,
            vec![CompletionItem::new("new", "/new", "Start a new session")],
        );
        let tab = KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        );
        let _cmds = update(&mut model, Msg::Key(tab));
        assert_eq!(model.input.value(), "/new ", "Tab 应用选中项并加空格");
        assert!(!model.completer.visible, "应用后弹窗关闭");
    }

    /// Tab 在无弹窗时触发补全（对齐 TS `handleTabCompletion`）：行首 `/`
    /// → slash 命令列表（同步），而不是插入 4 个空格。
    #[test]
    fn tab_without_popup_triggers_slash_completion() {
        let mut model = Model::new(100, 30);
        model
            .completer
            .set_commands(vec![crate::components::CompletionCommand::new(
                "model",
                "Select model (opens selector UI)",
            )
            .with_argument_hint("<provider/model>")]);
        model.input.set_value("/mo");
        let tab = KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        );
        let _cmds = update(&mut model, Msg::Key(tab));
        assert!(model.completer.visible, "Tab 打开 slash 补全");
        assert_eq!(model.completer.query, "mo");
        assert_eq!(model.completer.results.len(), 1, "fuzzy mo → /model");
        assert_eq!(model.input.value(), "/mo", "不插入空格");
    }

    // ── 补全触发上下文（对齐 TS editor.ts 触发规则）────────────────────

    /// 行首 `/` 触发 slash 命令补全：候选同步算出（fuzzy），弹窗立即可见，
    /// 不需要异步请求（对齐 TS 的 fuzzyFilter；同步实现避免 Enter 竞态）。
    #[test]
    fn typing_slash_triggers_command_completion_request() {
        let mut model = Model::new(100, 30);
        model.completer.set_commands(vec![
            crate::components::CompletionCommand::new("model", "Select model (opens selector UI)")
                .with_argument_hint("<provider/model>"),
            crate::components::CompletionCommand::new("new", "Start a new session"),
        ]);
        let cmds = update(
            &mut model,
            Msg::Key(KeyEvent::new(
                crossterm::event::KeyCode::Char('/'),
                crossterm::event::KeyModifiers::NONE,
            )),
        );
        assert!(model.completer.visible);
        assert_eq!(cmds.len(), 0, "slash 补全同步完成，无异步请求: {cmds:?}");
        assert_eq!(model.completer.results.len(), 2, "全部命令列出");
        // 继续输入 query 做 fuzzy 过滤。
        update(
            &mut model,
            Msg::Key(KeyEvent::new(
                crossterm::event::KeyCode::Char('m'),
                crossterm::event::KeyModifiers::NONE,
            )),
        );
        assert_eq!(model.completer.results.len(), 1, "fuzzy 'm' 只留 /model");
        assert_eq!(model.completer.results[0].value, "model");
    }

    /// `@` 在 token 边界（行首/空白后）触发附件补全，带 20ms debounce。
    #[test]
    fn at_at_token_boundary_triggers_with_debounce() {
        let mut model = Model::new(100, 30);
        let cmds = update(
            &mut model,
            Msg::Key(KeyEvent::new(
                crossterm::event::KeyCode::Char('@'),
                crossterm::event::KeyModifiers::NONE,
            )),
        );
        assert!(model.completer.visible, "@ 打开文件补全");
        let req = cmds.iter().find_map(|c| match c {
            Cmd::RequestCompletion(r) => Some(r),
            _ => None,
        });
        let req = req.expect("at 请求");
        assert_eq!(req.trigger, CompletionTrigger::At);
        assert_eq!(
            req.debounce_ms, 20,
            "附件补全 debounce 对齐 TS ATTACHMENT_AUTOCOMPLETE_DEBOUNCE_MS"
        );
    }

    /// `@` 在词中间不触发（对齐 TS token 边界）。
    #[test]
    fn at_mid_word_does_not_trigger() {
        let mut model = Model::new(100, 30);
        for ch in ['a', 'b', 'c', '@'] {
            update(
                &mut model,
                Msg::Key(KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    crossterm::event::KeyModifiers::NONE,
                )),
            );
        }
        assert!(!model.completer.visible, "abc@ 不应触发 @ 补全");
        assert_eq!(model.input.value(), "abc@");
    }

    /// `/cmd `（空格后）触发命令参数补全；未注册参数补全的命令不触发。
    #[test]
    fn slash_argument_completion_only_when_registered() {
        let mut model = Model::new(100, 30);
        let with_args =
            crate::components::CompletionCommand::new("model", "Select model (opens selector UI)")
                .with_argument_hint("<provider/model>")
                .with_argument_completions(std::sync::Arc::new(|_p: String| {
                    Box::pin(async { Some(Vec::new()) })
                }));
        model.completer.set_commands(vec![
            with_args,
            crate::components::CompletionCommand::new("name", "Set session display name"),
        ]);
        // `/cmd g` → Argument 请求。
        let mut last = Vec::new();
        for ch in ['/', 'm', 'o', 'd', 'e', 'l', ' ', 'g'] {
            last = update(
                &mut model,
                Msg::Key(KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    crossterm::event::KeyModifiers::NONE,
                )),
            );
        }
        let req = last.iter().find_map(|c| match c {
            Cmd::RequestCompletion(r) => Some(r),
            _ => None,
        });
        let req = req.expect("model 参数请求");
        assert_eq!(req.trigger, CompletionTrigger::Argument);
        assert_eq!(req.command.as_deref(), Some("model"));
        assert_eq!(req.query, "g");

        // `/name x` → 无参数补全注册 → 弹窗关闭、无请求。
        let mut model2 = Model::new(100, 30);
        model2
            .completer
            .set_commands(vec![crate::components::CompletionCommand::new(
                "name",
                "Set session display name",
            )]);
        for ch in ['/', 'n', 'a', 'm', 'e', ' ', 'x'] {
            update(
                &mut model2,
                Msg::Key(KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    crossterm::event::KeyModifiers::NONE,
                )),
            );
        }
        assert!(!model2.completer.visible, "无参数补全不弹窗");
    }

    /// Tab 在非 slash 上下文触发强制路径补全（对齐 TS handleTabCompletion）。
    #[test]
    fn tab_forces_path_completion() {
        let mut model = Model::new(100, 30);
        for ch in ['s', 'r', 'c'] {
            update(
                &mut model,
                Msg::Key(KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    crossterm::event::KeyModifiers::NONE,
                )),
            );
        }
        let cmds = update(
            &mut model,
            Msg::Key(KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            )),
        );
        assert!(model.completer.visible, "Tab 打开路径补全");
        let req = cmds.iter().find_map(|c| match c {
            Cmd::RequestCompletion(r) => Some(r),
            _ => None,
        });
        let req = req.expect("path 请求");
        assert_eq!(req.trigger, CompletionTrigger::At);
        assert!(req.force, "Tab = force");
        assert_eq!(req.prefix, "src");
        assert_eq!(req.debounce_ms, 0);
    }
    /// The footer stats line matches the TS FooterComponent: token totals
    /// (`↑in ↓out Rcache Wcache`), cost, and the context display
    /// `{pct}%/{window} (auto)` colorized by threshold; the model label is
    /// right-aligned with the provider prefix and thinking level when the
    /// model reasons.
    #[test]
    fn footer_renders_ts_stats_and_model_label() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.model_name = "mock-model".into();
        model.provider = Some("openai".into());
        model.available_provider_count = 2;
        model.reasoning = true;
        model.thinking_level = Some("low".into());
        model.context_usage_pct = 42.5;
        model.context_usage_known = true;
        model.context_window = 200_000;
        model.usage_totals = UsageTotals {
            input: 1_234,
            output: 56_789,
            cache_read: 10_000,
            cache_write: 2_000,
            cost: 0.1234,
            cache_hit_rate: Some(80.0),
        };

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Line 2 (y=29): stats start with `↑1.2k` (formatTokens(1234)).
        assert_eq!(buf[(0, 29)].symbol(), "\u{2191}", "input arrow");
        assert_eq!(buf[(1, 29)].symbol(), "1", "input tokens");
        assert_eq!(buf[(2, 29)].symbol(), ".", "one decimal k");
        assert_eq!(buf[(3, 29)].symbol(), "2", "input tokens k");
        assert_eq!(buf[(4, 29)].symbol(), "k", "input tokens k suffix");
        // `↓57k` follows (formatTokens(56789) = 57k, rounded).
        assert_eq!(buf[(6, 29)].symbol(), "\u{2193}", "output arrow");
        assert_eq!(buf[(7, 29)].symbol(), "5", "output tokens");
        assert_eq!(buf[(8, 29)].symbol(), "7", "output tokens");
        assert_eq!(buf[(9, 29)].symbol(), "k", "output tokens k suffix");
        // `R10k W2.0k CH80.0% $0.123` then the context display.
        assert_eq!(buf[(11, 29)].symbol(), "R", "cache read");
        assert_eq!(buf[(16, 29)].symbol(), "W", "cache write");
        assert_eq!(buf[(18, 29)].symbol(), ".", "cache write decimal");
        assert_eq!(buf[(22, 29)].symbol(), "C", "cache hit rate");
        assert_eq!(buf[(24, 29)].symbol(), "8", "cache hit rate pct");
        assert_eq!(buf[(30, 29)].symbol(), "$", "cost");
        // Context display `42.5%/200k (auto)` — starts after the cost.
        let ctx_start = 30 + "$0.123".len() + 1;
        assert_eq!(buf[(ctx_start as u16, 29)].symbol(), "4", "context pct");
        assert_eq!(
            buf[(ctx_start as u16 + 4, 29)].symbol(),
            "%",
            "context pct %"
        );
        assert_eq!(
            buf[(ctx_start as u16 + 5, 29)].symbol(),
            "/",
            "context window sep"
        );
        assert_eq!(
            buf[(ctx_start as u16 + 6, 29)].symbol(),
            "2",
            "context window"
        );
        assert_eq!(
            buf[(ctx_start as u16 + 9, 29)].symbol(),
            "k",
            "context window k"
        );
        // ` (auto)` suffix.
        assert_eq!(buf[(ctx_start as u16 + 10, 29)].symbol(), " ", "auto pad");
        assert_eq!(
            buf[(ctx_start as u16 + 11, 29)].symbol(),
            "(",
            "auto indicator"
        );
        assert_eq!(
            buf[(ctx_start as u16 + 16, 29)].symbol(),
            ")",
            "auto indicator end"
        );

        // Right-aligned model label: `(openai) mock-model • low`.
        let right_label = "(openai) mock-model \u{2022} low";
        let mut model_col = 0u16;
        for x in (0..100).rev() {
            if buf[(x, 29)].symbol() != " " {
                model_col = x.saturating_sub(right_label.chars().count() as u16 - 1);
                break;
            }
        }
        assert_eq!(buf[(model_col, 29)].symbol(), "(", "provider prefix");
        assert_eq!(buf[(model_col + 9, 29)].symbol(), "m", "model name");
        assert_eq!(
            buf[(model_col + 20, 29)].symbol(),
            "\u{2022}",
            "thinking bullet"
        );
        assert_eq!(buf[(model_col + 22, 29)].symbol(), "l", "thinking level");
    }

    /// Footer line 1 appends the session name after the branch:
    /// `~/path (branch) • name` (TS `pwd • sessionName`).
    #[test]
    fn footer_line1_renders_session_name() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.cwd = "/tmp".into();
        model.git_branch = Some("main".into());
        model.session_name = Some("My Session".into());

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Line 1 (y=28): `/tmp (main) • My Session` in dim.
        assert_eq!(buf[(0, 28)].symbol(), "/", "pwd starts");
        assert_eq!(buf[(5, 28)].symbol(), "(", "branch paren");
        assert_eq!(buf[(10, 28)].symbol(), ")", "branch close");
        assert_eq!(buf[(12, 28)].symbol(), "\u{2022}", "session bullet");
        assert_eq!(buf[(14, 28)].symbol(), "M", "session name");
        assert_eq!(buf[(0, 28)].fg, theme::DIM, "pwd line dim");
    }

    /// `format_cwd_for_footer` matches TS `formatCwdForFooter`: only the home
    /// directory and its descendants are abbreviated; siblings that merely
    /// share the prefix are left untouched (TS `footer-width.test.ts`).
    #[test]
    fn format_cwd_for_footer_matches_ts_path_semantics() {
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            format_cwd_for_footer("/home/user2", Some("/home/user")),
            "/home/user2"
        );
        assert_eq!(format_cwd_for_footer("/home/user", Some("/home/user")), "~");
        assert_eq!(
            format_cwd_for_footer("/home/user/project", Some("/home/user")),
            format!("~{sep}project")
        );
        // No home (or an empty one) → cwd unchanged.
        assert_eq!(format_cwd_for_footer("/tmp/project", None), "/tmp/project");
        assert_eq!(
            format_cwd_for_footer("/tmp/project", Some("")),
            "/tmp/project"
        );
    }

    /// A too-wide stats line is truncated with a dim `...` before the
    /// right-aligned model label is placed (TS `truncateToWidth(statsLeft)`).
    #[test]
    fn truncate_spans_appends_ellipsis_when_too_wide() {
        let spans = vec![Span::raw("abcdefghij")];
        let out = truncate_spans_to_width(spans, 5, Style::new());
        let text: String = out.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ab...");
    }

    /// Subscription-backed providers append ` (sub)` to the cost and the
    /// `(provider)` prefix stays hidden with a single provider (TS
    /// `usingSubscription` + `getAvailableProviderCount() > 1`).
    #[test]
    fn footer_marks_subscription_costs() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(120, 30);
        model.model_name = "test-model".into();
        model.provider = Some("kimi-coding".into());
        model.using_subscription = true;
        model.context_usage_known = true;
        model.context_window = 200_000;
        model.usage_totals = UsageTotals {
            input: 100,
            output: 10,
            cost: 1.234,
            ..Default::default()
        };

        let mut terminal = RatTerminal::new(TestBackend::new(120, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let line: String = (0..120).map(|x| buf[(x, 29)].symbol()).collect();
        assert!(
            line.contains("$1.234 (sub)"),
            "subscription marker: {line:?}"
        );
        assert!(
            !line.contains("(kimi-coding)"),
            "single provider prefix hidden: {line:?}"
        );
    }

    /// `PI_EXPERIMENTAL=1` appends the dim bullet + bold warning `xp` badge
    /// after the context display (TS `• xp`).
    #[test]
    fn footer_appends_experimental_badge() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(120, 30);
        model.model_name = "m".into();
        model.experimental = true;
        model.context_usage_known = true;
        model.context_window = 200_000;

        let mut terminal = RatTerminal::new(TestBackend::new(120, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let line: String = (0..120).map(|x| buf[(x, 29)].symbol()).collect();
        assert!(line.contains("\u{2022} xp"), "experimental badge: {line:?}");
    }

    /// An unknown context percentage renders `?/{window} (auto)` and stays
    /// dim (TS `contextUsage.percent === null` after compaction).
    #[test]
    fn footer_shows_question_mark_when_context_unknown() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(120, 30);
        model.model_name = "m".into();
        model.context_usage_known = false;
        model.context_window = 200_000;

        let mut terminal = RatTerminal::new(TestBackend::new(120, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let line: String = (0..120).map(|x| buf[(x, 29)].symbol()).collect();
        assert!(line.contains("?/200k (auto)"), "unknown context: {line:?}");
    }

    /// The startup header renders the TS compact text: logo (accent bold +
    /// dim version) and the one-line hints. Ctrl+O (ToggleToolExpansion)
    /// switches to the expanded list.
    #[test]
    fn startup_header_renders_compact_and_expands() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Logo row: `Pi` wordmark in accent bold with a dim version label.
        assert_eq!(buf[(0, 0)].symbol(), "P", "logo P");
        assert_eq!(buf[(0, 0)].fg, theme::ACCENT, "logo accent");
        assert!(buf[(0, 0)].modifier.contains(Modifier::BOLD), "logo bold");
        assert_eq!(buf[(3, 0)].symbol(), "v", "version prefix");
        assert_eq!(buf[(3, 0)].fg, theme::DIM, "version dim");

        // Compact hints row: `escape interrupt · ctrl+c clear · / commands ·
        // ! bash · ctrl+o more`.
        assert_eq!(buf[(0, 1)].symbol(), "e", "escape key");
        assert_eq!(buf[(0, 1)].fg, theme::DIM, "key dim");
        assert_eq!(buf[(7, 1)].symbol(), "i", "interrupt desc");
        assert_eq!(buf[(7, 1)].fg, theme::MUTED, "desc muted");
        assert_eq!(buf[(17, 1)].symbol(), "\u{00b7}", "separator");
        assert_eq!(buf[(19, 1)].symbol(), "c", "ctrl+c key");
        assert_eq!(buf[(34, 1)].symbol(), "/", "slash key");
        assert_eq!(buf[(47, 1)].symbol(), "!", "bang key");
        assert_eq!(buf[(56, 1)].symbol(), "c", "ctrl+o key");

        // Press hint.
        assert_eq!(buf[(0, 2)].symbol(), "P", "press hint");

        // Ctrl+O expands: the full keybinding list appears.
        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(0, 1)].symbol(), "e", "expanded: escape to interrupt");
        assert_eq!(buf[(0, 2)].symbol(), "c", "expanded: ctrl+c to clear");
        assert_eq!(buf[(0, 3)].symbol(), "c", "expanded: ctrl+c twice to exit");
        assert_eq!(buf[(0, 4)].symbol(), "c", "expanded: ctrl+z to suspend");
        assert_eq!(
            buf[(0, 5)].symbol(),
            "c",
            "expanded: ctrl+k to delete to end"
        );
        assert_eq!(buf[(0, 6)].symbol(), "s", "expanded: shift+tab");
        assert_eq!(buf[(0, 7)].symbol(), "c", "expanded: ctrl+p");
        assert_eq!(buf[(0, 8)].symbol(), "c", "expanded: ctrl+l");
        assert_eq!(buf[(0, 9)].symbol(), "c", "expanded: ctrl+o");
        assert_eq!(buf[(0, 10)].symbol(), "c", "expanded: ctrl+t");
        assert_eq!(buf[(0, 11)].symbol(), "c", "expanded: ctrl+g");
        assert_eq!(buf[(0, 12)].symbol(), "/", "expanded: slash");
        assert_eq!(buf[(0, 13)].symbol(), "!", "expanded: bang");
        assert_eq!(buf[(0, 14)].symbol(), "!", "expanded: double bang");
        assert_eq!(buf[(0, 15)].symbol(), "a", "expanded: alt+enter");
        assert_eq!(buf[(0, 16)].symbol(), "a", "expanded: alt+up");
        assert_eq!(buf[(0, 17)].symbol(), "c", "expanded: ctrl+v");
        assert_eq!(buf[(0, 18)].symbol(), "d", "expanded: drop files");
    }

    /// Tool calls render their args below the title (TS fallback: blank
    /// line + `JSON.stringify(args, null, 2)` in the default text color).
    #[test]
    fn tool_block_renders_args_json() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-1".into(),
                "search".into(),
                "{\n  \"path\": \"a.txt\"\n}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Title row: `search` bold on toolPendingBg.
        let title_row = (0..24)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_PENDING_BG && buf[(1, y)].symbol() == "s")
            .expect("title row");
        assert!(
            buf[(1, title_row)].modifier.contains(Modifier::BOLD),
            "title bold"
        );
        // Blank separator row.
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank after title");
        // Args row: `{` in the default text color (no fg override).
        assert_eq!(buf[(1, title_row + 2)].symbol(), "{", "args row");
        assert_eq!(
            buf[(1, title_row + 2)].fg,
            Color::Reset,
            "args in default text color"
        );
        assert_eq!(buf[(1, title_row + 3)].symbol(), " ", "args indent");
        assert_eq!(buf[(3, title_row + 3)].symbol(), "\"", "args second row");
        assert_eq!(buf[(1, title_row + 4)].symbol(), "}", "args last row");
    }

    /// The bash tool uses the TS bash renderer: `$ {command}` bold title
    /// (+ muted timeout suffix), tail-5-line preview with a leading
    /// `... (N earlier lines, ctrl+o to expand)` hint when output is
    /// skipped, and the muted `Took {x.x}s` timer line once finished.
    #[test]
    fn bash_tool_renders_dollar_title_tail_preview_and_timer() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        let output: String = (1..=9).map(|i| format!("out{i}\n")).collect();
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\n  \"command\": \"echo hi\",\n  \"timeout\": 30\n}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), output),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Title: `$ echo hi` bold + muted ` (timeout 30s)`.
        let title_row = (0..20)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_SUCCESS_BG && buf[(1, y)].symbol() == "$")
            .expect("bash title");
        // `$ echo hi` — col 1 = `$`, col 3 = first command char.
        assert_eq!(buf[(3, title_row)].symbol(), "e", "$ command");
        assert!(
            buf[(1, title_row)].modifier.contains(Modifier::BOLD),
            "title bold"
        );
        assert_eq!(buf[(11, title_row)].symbol(), "(", "timeout suffix");
        assert_eq!(buf[(11, title_row)].fg, theme::MUTED, "timeout muted");
        assert_eq!(buf[(22, title_row)].symbol(), "s", "timeout unit");

        // No args JSON for bash (the command lives in the title).
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank line");

        // Tail preview: 9 visual lines → last 5 kept, 4 earlier skipped.
        // Rows: blank + hint + 5 lines.
        assert_eq!(buf[(1, title_row + 2)].symbol(), ".", "earlier hint");
        assert_eq!(buf[(1, title_row + 2)].fg, theme::MUTED, "hint muted");
        assert_eq!(buf[(23, title_row + 2)].symbol(), "c", "hint key");
        assert_eq!(buf[(1, title_row + 3)].symbol(), "o", "tail line 1 (out5)");
        assert_eq!(buf[(1, title_row + 7)].symbol(), "o", "tail line 5 (out9)");
        assert_eq!(buf[(1, title_row + 8)].symbol(), " ", "blank before timer");

        // Timer: `Took 0.0s` muted (finished instantly in the test).
        assert_eq!(buf[(1, title_row + 9)].symbol(), "T", "Took label");
        assert_eq!(buf[(1, title_row + 9)].fg, theme::MUTED, "timer muted");

        // Ctrl+O expands: all 9 lines, no hint, no skipped count.
        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..20)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_SUCCESS_BG && buf[(1, y)].symbol() == "$")
            .expect("bash title expanded");
        assert_eq!(
            buf[(1, title_row + 2)].symbol(),
            "o",
            "expanded line 1 (out1)"
        );
        assert_eq!(
            buf[(1, title_row + 10)].symbol(),
            "o",
            "expanded line 9 (out9)"
        );
        assert_eq!(
            buf[(2, title_row + 3)].symbol(),
            "u",
            "expanded line 2 second char"
        );
    }

    /// A running bash tool shows the live `Elapsed {x.x}s` line (the tick
    /// re-renders it); once finished it switches to `Took {x.x}s`.
    #[test]
    fn bash_tool_shows_elapsed_while_running() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"sleep 1\"}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Running → `Elapsed` (pending background).
        let title_row = (0..20)
            .find(|&y| buf[(1, y)].bg == theme::TOOL_PENDING_BG && buf[(1, y)].symbol() == "$")
            .expect("bash title");
        let timer = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "E" && buf[(1, y)].fg == theme::MUTED)
            .expect("elapsed line");
        assert!(timer > title_row, "timer below the title");
        // `Elapsed 0.0s` — the unit `s` sits after the one-decimal value.
        assert_eq!(buf[(12, timer)].symbol(), "s", "elapsed seconds unit");
    }

    /// Tool calls interleave with messages in event order (TS
    /// chatContainer): a tool call sits *after* the assistant message that
    /// requested it — not all tools above all messages. The transcript
    /// order is user → assistant → tool → user.
    #[test]
    fn tool_blocks_interleave_with_messages_in_event_order() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 60);
        model.context_usage_known = true;
        update(&mut model, Msg::NewMessage("user".into(), "first".into()));
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "calling tool".into()),
        );
        update(
            &mut model,
            Msg::ToolStart(
                "tc-1".into(),
                "bash".into(),
                "{\"command\": \"echo hi\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "hi\n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-1".into(), "bash".into(), false),
        );
        update(&mut model, Msg::NewMessage("user".into(), "second".into()));

        let mut terminal = RatTerminal::new(TestBackend::new(100, 60)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Scan the transcript rows (after the header) for the block order.
        let row_of = |needle: &str, bg: ratatui::style::Color| -> u16 {
            (0..60u16)
                .find(|&y| buf[(1, y)].symbol() == needle && buf[(1, y)].bg == bg)
                .unwrap_or(u16::MAX)
        };
        let user1 = row_of("f", theme::USER_MESSAGE_BG);
        let tool = row_of("$", theme::TOOL_SUCCESS_BG);
        let user2 = row_of("s", theme::USER_MESSAGE_BG);
        // The assistant text sits between user1 and the tool (no box bg).
        let assistant = (0..60u16)
            .find(|&y| buf[(0, y)].symbol() == "c")
            .unwrap_or(u16::MAX);
        assert!(user1 < assistant, "user1 before assistant");
        assert!(assistant < tool, "assistant before its tool call");
        assert!(tool < user2, "tool before user2 — interleaved, not above");
    }

    /// The read renderer (TS `formatReadCall`): title `read {path}{:range}`
    /// with the path in accent and the range in warning; the content only
    /// renders when expanded (TS `formatReadResult` returns "" unless
    /// expanded).
    #[test]
    fn read_tool_shows_title_only_until_expanded() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        update(
            &mut model,
            Msg::ToolStart(
                "tc-r".into(),
                "read".into(),
                "{\n  \"file_path\": \"/work/src/main.rs\",\n  \"offset\": 10,\n  \"limit\": 5\n}"
                    .into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-r".into(), "read".into(), "line1\nline2\n".into()),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Title: `read /work/src/main.rs:10-14` — "read" bold, path
        // accent, range warning.
        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "r" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("read title");
        assert!(
            buf[(1, title_row)].modifier.contains(Modifier::BOLD),
            "read bold"
        );
        assert_eq!(buf[(6, title_row)].symbol(), "/", "path starts");
        assert_eq!(buf[(6, title_row)].fg, theme::ACCENT, "path accent");
        assert_eq!(buf[(23, title_row)].symbol(), ":", "range starts");
        assert_eq!(buf[(23, title_row)].fg, theme::WARNING, "range warning");

        // Collapsed: no output content (title only).
        assert_eq!(
            buf[(1, title_row + 1)].symbol(),
            " ",
            "no content collapsed"
        );
        assert_ne!(buf[(1, title_row + 1)].symbol(), "l", "content hidden");

        // Expanded: content shows.
        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "r" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("read title expanded");
        assert_eq!(
            buf[(1, title_row + 2)].symbol(),
            "l",
            "content visible when expanded"
        );
    }

    /// Expanded read output shows the **whole** result (TS `formatReadResult`:
    /// `maxLines = options.expanded ? lines.length : 10`) — Ctrl+O must expand
    /// past the 10-line preview instead of keeping the "ctrl+o to expand" hint.
    #[test]
    fn read_tool_expanded_shows_all_lines() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 40);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        update(
            &mut model,
            Msg::ToolStart(
                "tc-r2".into(),
                "read".into(),
                "{\"file_path\": \"/work/src/main.rs\"}".into(),
            ),
        );
        let output: String = (0..30).map(|i| format!("line{i}\n")).collect();
        update(
            &mut model,
            Msg::SetToolOutput("tc-r2".into(), "read".into(), output),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 40)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let collapsed = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();

        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let expanded = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();

        // Collapsed: no content at all (title only).
        assert!(
            !collapsed.contains("line0"),
            "collapsed read shows no content"
        );
        // Expanded: the last of the 30 lines is rendered, and the preview hint
        // is gone.
        assert!(
            expanded.contains("line29"),
            "expanded read shows the tail of the result"
        );
        assert!(
            !expanded.contains("more lines"),
            "expanded read must not keep the ctrl+o hint"
        );
    }

    /// A long title for the non-bash renderers (read/grep) must word-wrap
    /// across multiple rows instead of being clipped at the box edge — same
    /// TS `Text` semantics as the bash title.
    #[test]
    fn long_read_and_grep_titles_wrap() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let long_path_str = "/work/".to_string() + &"deepdir/".repeat(10) + "main.rs";
        let mut model = Model::new(50, 30);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        update(
            &mut model,
            Msg::ToolStart(
                "tc-r".into(),
                "read".into(),
                format!("{{\"file_path\":\"{long_path_str}\"}}"),
            ),
        );
        let mut terminal = RatTerminal::new(TestBackend::new(50, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let (rows, text) = collect_bold_title_rows(buf, 50, "r");
        assert!(rows >= 2, "read title must wrap, got {rows} row(s)");
        let expected: String = format!("read {long_path_str}")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let actual: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(actual, expected, "wrapped read title preserves the path");

        let long_pattern = "TODO".repeat(20);
        let mut model = Model::new(50, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-g".into(),
                "grep".into(),
                format!("{{\"pattern\":\"{long_pattern}\",\"path\":\"src\"}}"),
            ),
        );
        let mut terminal = RatTerminal::new(TestBackend::new(50, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let (rows, text) = collect_bold_title_rows(buf, 50, "g");
        assert!(rows >= 2, "grep title must wrap, got {rows} row(s)");
        let expected: String = format!("grep /{long_pattern}/ in src")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let actual: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            actual, expected,
            "wrapped grep title preserves pattern/path"
        );
    }

    /// Collect the consecutive non-blank boxed rows starting at the first row
    /// whose column 1 is `first` in bold (the tool title), returning
    /// `(row_count, concatenated_text)`. Word-wrap drops boundary whitespace,
    /// so callers compare with whitespace filtered out.
    fn collect_bold_title_rows(buf: &Buffer, width: u16, first: &str) -> (usize, String) {
        let start = (0..buf.area.height)
            .find(|&y| {
                buf[(1, y)].symbol() == first && buf[(1, y)].modifier.contains(Modifier::BOLD)
            })
            .expect("tool title row");
        let mut rows = 0;
        let mut text = String::new();
        let mut y = start;
        while y < buf.area.height {
            let line: String = (1..width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            text.push_str(trimmed);
            rows += 1;
            y += 1;
        }
        (rows, text)
    }

    /// The grep renderer (TS `formatGrepCall`): `grep /{pattern}/ in
    /// {path}` — "grep" bold, pattern accent, ` in path` in toolOutput.
    #[test]
    fn grep_tool_renders_pattern_call_line() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-g".into(),
                "grep".into(),
                "{\n  \"pattern\": \"TODO\",\n  \"path\": \"src\"\n}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-g".into(), "grep".into(), "src/main.rs:1:TODO\n".into()),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "g" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("grep title");
        assert_eq!(buf[(6, title_row)].symbol(), "/", "pattern slashes");
        assert_eq!(buf[(6, title_row)].fg, theme::ACCENT, "pattern accent");
        assert_eq!(buf[(13, title_row)].symbol(), "i", "in path");
        assert_eq!(
            buf[(13, title_row)].fg,
            theme::TOOL_OUTPUT,
            "in path toolOutput"
        );
        // Output renders below a blank line (grep shows output collapsed).
        assert_eq!(buf[(1, title_row + 2)].symbol(), "s", "grep result line");
    }

    /// The bash truncation metadata renders the TS warning line
    /// `[Truncated: showing N of M lines]` / `[Full output: path]`.
    #[test]
    fn bash_tool_renders_truncation_warning() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"make\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), "out\n".into()),
        );
        update(
            &mut model,
            Msg::SetToolTruncation(
                "tc-b".into(),
                Some(ToolTruncation {
                    truncated: true,
                    truncated_by: Some("lines".into()),
                    output_lines: 100,
                    total_lines: 500,
                    max_lines: 2000,
                    max_bytes: 51200,
                    full_output_path: Some("/tmp/pi-out.txt".into()),
                    ..ToolTruncation::default()
                }),
            ),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "$" && buf[(1, y)].bg == theme::TOOL_SUCCESS_BG)
            .expect("bash title");
        // Warning line: `[Full output: /tmp/pi-out.txt. Truncated: showing
        // 100 of 500 lines]` in the warning color.
        let warn_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "[" && buf[(1, y)].fg == theme::WARNING)
            .expect("warning line");
        assert!(warn_row > title_row, "warning below the title");
        assert_eq!(buf[(2, warn_row)].symbol(), "F", "Full output");
        assert_eq!(buf[(30, warn_row)].symbol(), ".", "joined warnings");
        assert_eq!(buf[(32, warn_row)].symbol(), "T", "Truncated");
        // Timer still present below the warning.
        let took_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "T" && buf[(1, y)].fg == theme::MUTED)
            .expect("Took line");
        assert!(took_row > warn_row, "timer below the warning");
    }

    /// TS `rebuildBashResultRenderComponent` strips the model-facing
    /// truncation footer (`\n\n[Showing ... Full output: path]`) from the
    /// displayed output and re-renders the warning from `details` — without
    /// the strip the footer would show twice (once as output text, once as
    /// the warning line).
    #[test]
    fn bash_tool_strips_truncation_footer_from_output() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        let footer = "\n\n[Showing lines 6-10 of 10. Full output: /tmp/pi-bash-x.log]";
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"make\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), format!("alpha\nbeta{footer}")),
        );
        update(
            &mut model,
            Msg::SetToolTruncation(
                "tc-b".into(),
                Some(ToolTruncation {
                    truncated: true,
                    truncated_by: Some("lines".into()),
                    output_lines: 5,
                    total_lines: 10,
                    max_lines: 2000,
                    max_bytes: 51200,
                    full_output_path: Some("/tmp/pi-bash-x.log".into()),
                    ..ToolTruncation::default()
                }),
            ),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "$")
            .expect("bash title");
        // The footer must not appear as output text: `S` (Showing) would be
        // its first char, but the only `[` in the block is the warning line.
        let output_row = title_row + 2;
        assert_eq!(
            buf[(1, output_row)].symbol(),
            "a",
            "alpha first output line"
        );
        let footer_start = (0..30u16).find(|&y| buf[(1, y)].symbol() == "S");
        assert_eq!(footer_start, None, "footer stripped from output");
        // The warning line still renders from details (one `[` row only).
        let warn_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "[" && buf[(1, y)].fg == theme::WARNING)
            .expect("warning line");
        assert_eq!(
            buf[(2, warn_row)].symbol(),
            "F",
            "warning starts Full output"
        );
    }

    /// Tool output is sanitized for display exactly like the TS renderers'
    /// `getTextOutput`: ANSI escape codes stripped, `\r` removed, binary
    /// control characters dropped (the raw tool result keeps ANSI for the
    /// model — only the TUI display cleans it).
    #[test]
    fn tool_output_strips_ansi_and_control_chars() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"echo hi\"}".into(),
            ),
        );
        // `\x1b[31mred\x1b[0m`, a CRLF, and a raw NUL control char.
        update(
            &mut model,
            Msg::SetToolOutput(
                "tc-b".into(),
                "bash".into(),
                "\u{1b}[31mred\u{1b}[0m\r\n\u{0}ok".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "$" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("bash title");
        // Output starts with the visible text `red` (no `\x1b[` garbage).
        assert_eq!(buf[(1, title_row + 2)].symbol(), "r", "ANSI stripped");
        assert_eq!(buf[(2, title_row + 2)].symbol(), "e", "second char");
        assert_eq!(buf[(3, title_row + 2)].symbol(), "d", "third char");
        // The CRLF collapsed to a single newline → `ok` on the next row
        // (no raw `\r` cell).
        assert_eq!(buf[(1, title_row + 3)].symbol(), "o", "CRLF collapsed");
        assert_eq!(buf[(2, title_row + 3)].symbol(), "k", "NUL removed");
    }

    /// Word-wrap matches the TS `Text` renderer: lines break at word
    /// boundaries (not mid-word), long tokens break at the column limit,
    /// tabs expand to 3 spaces, and every line is right-trimmed.
    #[test]
    fn visual_lines_wrap_at_word_boundaries() {
        // `aaaa bbbb` at width 4: TS `wrapTextWithAnsi` keeps the space
        // with the first line → `["aaaa","bbbb"]` (the old greedy
        // per-column wrap produced `["aaaa"," bbb","b"]`).
        assert_eq!(visual_lines("aaaa bbbb", 4), vec!["aaaa", "bbbb"]);
        // Long token breaks at the column limit (CJK wide glyph = 2 cols):
        // chunks of ≤6 columns → "你好世"(6) / "界hell"(6) / "o"(1).
        assert_eq!(
            visual_lines("你好世界hello", 6),
            vec!["你好世", "界hell", "o"]
        );
        // Tabs expand to 3 spaces (TS `Text.render`).
        assert_eq!(visual_lines("a\tb", 20), vec!["a   b"]);
        // Trailing whitespace is trimmed.
        assert_eq!(visual_lines("foo   ", 20), vec!["foo"]);
        // Empty input → no lines (TS `truncateToVisualLines`).
        assert!(visual_lines("", 20).is_empty());
    }

    /// `formatBashCall` arg handling: a non-string `command` renders
    /// `[invalid arg]` in the error color, an empty/missing command renders
    /// `...` in the toolOutput color, and a fractional timeout keeps its
    /// exact value while `0` renders no suffix (TS truthy check).
    #[test]
    fn bash_title_handles_invalid_command_and_timeout() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-1".into(),
                "bash".into(),
                "{\"command\": 123, \"timeout\": 0}".into(),
            ),
        );
        update(
            &mut model,
            Msg::ToolStart(
                "tc-2".into(),
                "bash".into(),
                "{\"command\": \"\", \"timeout\": 1.5}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let rows: Vec<u16> = (0..24u16)
            .filter(|&y| buf[(1, y)].symbol() == "$")
            .collect();
        assert_eq!(rows.len(), 2, "two bash titles");
        // tc-1: `[invalid arg]` in error color; timeout 0 → no suffix.
        let r1 = rows[0];
        assert_eq!(buf[(3, r1)].symbol(), "[", "invalid arg bracket");
        assert_eq!(buf[(3, r1)].fg, theme::ERROR, "invalid arg error color");
        assert_eq!(buf[(16, r1)].symbol(), " ", "no timeout suffix for 0");
        // tc-2: `...` in toolOutput color; fractional timeout 1.5 kept.
        let r2 = rows[1];
        assert_eq!(buf[(3, r2)].symbol(), ".", "empty command ellipsis");
        assert_eq!(buf[(3, r2)].fg, theme::TOOL_OUTPUT, "ellipsis toolOutput");
        assert_eq!(buf[(7, r2)].symbol(), "(", "timeout suffix");
        assert_eq!(buf[(17, r2)].symbol(), ".", "fractional timeout dot");
        assert_eq!(buf[(19, r2)].symbol(), "s", "timeout unit");
    }

    /// A running bash tool with no output renders the timer without a
    /// stray blank after the title (TS only prepends the newline inside the
    /// output Text when output exists), and whitespace-only output renders
    /// no output rows either.
    #[test]
    fn bash_tool_no_output_has_no_extra_blank() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"true\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), "\n  \n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "$")
            .expect("bash title");
        // Whitespace-only output: no blank/output rows, timer directly
        // after the title (title + blank + timer).
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank before timer");
        assert_eq!(buf[(1, title_row + 2)].symbol(), "T", "Took directly after");
    }

    /// read truncation warnings (TS `formatReadResult`): expanded read with
    /// `details.truncation` renders `[Truncated: showing N of M lines (N
    /// line limit)]` in the warning color.
    #[test]
    fn read_tool_renders_truncation_warning() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-r".into(),
                "read".into(),
                "{\"file_path\": \"/tmp/a.rs\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-r".into(), "read".into(), "line1\nline2\n".into()),
        );
        update(
            &mut model,
            Msg::SetToolTruncation(
                "tc-r".into(),
                Some(ToolTruncation {
                    truncated: true,
                    truncated_by: Some("lines".into()),
                    output_lines: 2,
                    total_lines: 500,
                    max_lines: 2000,
                    max_bytes: 51200,
                    full_output_path: None,
                    ..ToolTruncation::default()
                }),
            ),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-r".into(), "read".into(), false),
        );

        // Collapsed: no content, no warning (TS `formatReadResult` = "").
        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let _title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "r" && buf[(1, y)].bg == theme::TOOL_SUCCESS_BG)
            .expect("read title");
        let warn =
            (0..30u16).find(|&y| buf[(1, y)].symbol() == "[" && buf[(1, y)].fg == theme::WARNING);
        assert_eq!(warn, None, "no warning while collapsed");

        // Expanded: content + warning line.
        update(&mut model, Msg::ToggleToolExpansion);
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..20u16)
            .find(|&y| buf[(1, y)].symbol() == "r" && buf[(1, y)].bg == theme::TOOL_SUCCESS_BG)
            .expect("read title expanded");
        assert_eq!(buf[(1, title_row + 2)].symbol(), "l", "content visible");
        let warn_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "[" && buf[(1, y)].fg == theme::WARNING)
            .expect("warning line expanded");
        assert_eq!(buf[(2, warn_row)].symbol(), "T", "Truncated");
        assert_eq!(buf[(36, warn_row)].symbol(), "(", "line limit paren");
    }

    /// grep truncation warnings (TS `formatGrepResult`): `[Truncated: N
    /// matches limit, ...]` joined with ", " in the warning color.
    #[test]
    fn grep_tool_renders_truncation_warning() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-g".into(),
                "grep".into(),
                "{\"pattern\": \"TODO\", \"path\": \"src\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-g".into(), "grep".into(), "src/a.rs:1:TODO\n".into()),
        );
        update(
            &mut model,
            Msg::SetToolTruncation(
                "tc-g".into(),
                Some(ToolTruncation {
                    truncated: false,
                    truncated_by: None,
                    output_lines: 0,
                    total_lines: 0,
                    max_lines: 0,
                    max_bytes: 0,
                    full_output_path: None,
                    match_limit_reached: Some(100),
                    ..ToolTruncation::default()
                }),
            ),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-g".into(), "grep".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let warn_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "[" && buf[(1, y)].fg == theme::WARNING)
            .expect("grep warning");
        // `[Truncated: 100 matches limit]`
        assert_eq!(buf[(2, warn_row)].symbol(), "T", "Truncated");
        assert_eq!(buf[(13, warn_row)].symbol(), "1", "match count 1");
        assert_eq!(buf[(14, warn_row)].symbol(), "0", "match count 0");
        assert_eq!(buf[(15, warn_row)].symbol(), "0", "match count 0");
    }

    /// The write renderer (TS `formatWriteCall`): title `write {path}`
    /// (`write` bold, path accent via `renderToolPath`), a blank line, then
    /// the first 10 `args.content` lines in toolOutput color with a
    /// trailing `... (N more lines, M total, ctrl+o to expand)` hint. The
    /// content is read from the call args, not the result output — TS
    /// `formatWriteResult` renders nothing on success.
    #[test]
    fn write_tool_renders_title_path_and_content_preview() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        let content: String = (1..=12).map(|i| format!("line{i}\n")).collect();
        let args = serde_json::json!({"path": "/work/src/main.ts", "content": content}).to_string();
        update(
            &mut model,
            Msg::ToolStart("tc-w".into(), "write".into(), args),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-w".into(), "write".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_SUCCESS_BG)
            .expect("write title");
        assert!(
            buf[(1, title_row)].modifier.contains(Modifier::BOLD),
            "write bold"
        );
        assert_eq!(buf[(7, title_row)].symbol(), "/", "path starts");
        assert_eq!(buf[(7, title_row)].fg, theme::ACCENT, "path accent");
        // Blank separator, then the first 10 content lines in toolOutput.
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank after title");
        assert_eq!(buf[(1, title_row + 2)].symbol(), "l", "content line 1");
        assert_eq!(
            buf[(1, title_row + 2)].fg,
            theme::TOOL_OUTPUT,
            "content toolOutput"
        );
        assert_eq!(buf[(1, title_row + 11)].symbol(), "l", "content line 10");
        // More-hint (muted, dim key): `... (2 more lines, 12 total, ctrl+o
        // to expand)`.
        let hint = title_row + 12;
        assert_eq!(buf[(1, hint)].symbol(), ".", "hint starts");
        assert_eq!(buf[(1, hint)].fg, theme::MUTED, "hint muted");
        assert_eq!(buf[(6, hint)].symbol(), "2", "remaining count");
        assert_eq!(buf[(20, hint)].symbol(), "1", "total first digit");
        assert_eq!(buf[(21, hint)].symbol(), "2", "total second digit");
        assert_eq!(buf[(30, hint)].symbol(), "c", "expand key");
        assert_eq!(buf[(30, hint)].fg, theme::DIM, "expand key dim");
        // A successful result renders no extra output rows.
        assert_eq!(buf[(1, hint + 1)].symbol(), " ", "no success result output");
    }

    /// TS `??`/`str()` null semantics: `file_path: null` falls back to
    /// `path` (accent), and `content: null` renders `""` → title only (not
    /// an invalid-arg error).
    #[test]
    fn write_tool_null_args_fall_back_like_ts() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        // file_path null → path used; content null → empty.
        update(
            &mut model,
            Msg::ToolStart(
                "tc-w".into(),
                "write".into(),
                "{\"file_path\": null, \"path\": \"/work/b.rs\", \"content\": null}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("write title");
        assert_eq!(
            buf[(7, title_row)].symbol(),
            "/",
            "file_path null → path used"
        );
        assert_eq!(buf[(7, title_row)].fg, theme::ACCENT, "path accent");
        // content null → empty string → title only (no invalid-arg error).
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "no invalid-arg text");
    }

    /// A failed write renders the result output in the error color (TS
    /// `formatWriteResult`: `\n` + error-colored text). The call content is
    /// shown first, then a blank line + the error output.
    #[test]
    fn write_tool_renders_error_result_in_error_color() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-w".into(),
                "write".into(),
                "{\"path\": \"a.txt\", \"content\": \"abc\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-w".into(), "write".into(), "Write error: boom\n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-w".into(), "write".into(), true),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_ERROR_BG)
            .expect("write title");
        // Call content: blank + `abc`.
        assert_eq!(
            buf[(1, title_row + 1)].symbol(),
            " ",
            "blank before content"
        );
        assert_eq!(buf[(1, title_row + 2)].symbol(), "a", "content");
        // Error result: blank + `Write error: boom` in error color.
        assert_eq!(
            buf[(1, title_row + 3)].symbol(),
            " ",
            "blank before error result"
        );
        assert_eq!(buf[(1, title_row + 4)].symbol(), "W", "error result");
        assert_eq!(
            buf[(1, title_row + 4)].fg,
            theme::ERROR,
            "error result color"
        );
    }

    /// TS `normalizeDisplayText` (drop `\r`), `trimTrailingEmptyLines` and
    /// `replaceTabs` (→ 3 spaces) apply to the write content preview; an
    /// empty `content` renders just the title.
    #[test]
    fn write_tool_normalizes_and_trims_content() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        // `\r` stripped, trailing blank lines trimmed, tabs → 3 spaces.
        update(
            &mut model,
            Msg::ToolStart(
                "tc-w".into(),
                "write".into(),
                "{\"path\": \"a.txt\", \"content\": \"a\\r\\nb\\tc\\n\\n\"}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("write title");
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank");
        assert_eq!(buf[(1, title_row + 2)].symbol(), "a", "line 1");
        assert_eq!(buf[(1, title_row + 3)].symbol(), "b", "line 2 tab start");
        assert_eq!(
            buf[(5, title_row + 3)].symbol(),
            "c",
            "tab expanded to 3 spaces"
        );
        // Trailing blank lines trimmed: no extra rows after line 2.
        assert_eq!(
            buf[(1, title_row + 4)].symbol(),
            " ",
            "no trailing blank content"
        );

        // Empty content → title only (TS `else if (fileContent)` is falsy).
        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-x".into(),
                "write".into(),
                "{\"path\": \"a.txt\", \"content\": \"\"}".into(),
            ),
        );
        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("write title empty");
        assert_eq!(
            buf[(1, title_row + 1)].symbol(),
            " ",
            "empty content renders title only"
        );
        assert_eq!(
            buf[(1, title_row + 2)].symbol(),
            " ",
            "no content rows after"
        );
    }

    /// A non-empty content string that normalizes to zero lines (all blank)
    /// still renders the blank separator after the title, matching TS
    /// `\n\n` + empty `join("\n")` — and the block height matches so the
    /// next block doesn't collide.
    #[test]
    fn write_tool_all_blank_content_renders_blank_separator_only() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-w".into(),
                "write".into(),
                "{\"path\": \"a.txt\", \"content\": \"\\n\\n\"}".into(),
            ),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let title_row = (0..24u16)
            .find(|&y| buf[(1, y)].symbol() == "w" && buf[(1, y)].bg == theme::TOOL_PENDING_BG)
            .expect("write title");
        // Title, blank separator, then nothing more (box bottom padding).
        assert_eq!(buf[(1, title_row + 1)].symbol(), " ", "blank separator");
        assert_eq!(buf[(1, title_row + 2)].symbol(), " ", "no content lines");
    }

    /// `stripAnsi` (TS utils/ansi.ts) removes CSI and OSC sequences but
    /// keeps plain text; `sanitize_output_text` additionally drops binary
    /// control characters and `\r` (TS `getTextOutput`).
    #[test]
    fn strip_ansi_and_sanitize_match_ts() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_ansi("\u{1b}[38;5;196mhi\u{1b}[m"), "hi");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{07}plain"), "plain");
        assert_eq!(strip_ansi("no codes"), "no codes");
        assert_eq!(
            sanitize_output_text("\u{1b}[31mred\u{1b}[0m\r\n\u{0}ok"),
            "red\nok"
        );
    }

    /// ratatui 0.29 的 `Terminal` 每帧**不重置 buffer**：diff 渲染只重绘
    /// 变化的 cell，未重绘的 cell 保留两个帧前写入的内容。当一个 Span/行
    /// 被裁剪（内容变短或整行消失）后，旧内容会在 A/B 两个 buffer 里
    /// 交替残留，导致屏幕上旧字符反复"回魂"。本测试复现：bash 输出从
    /// 3 行缩成 1 行后，第 3 帧仍不能出现被裁剪掉的旧行。
    #[test]
    fn body_clears_stale_cells_after_output_shrinks() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"make\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), "alpha\nbeta\ngamma\n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");

        // Frame 1: full output (3 rows) visible.
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let beta_row = (0..30u16)
            .find(|&y| buf[(1, y)].symbol() == "b" && buf[(2, y)].symbol() == "e")
            .expect("beta row frame 1");

        // Output shrinks to one line (snapshot replacement semantics).
        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), "alpha\n".into()),
        );

        // Frame 2: stale rows must be erased.
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(1, beta_row)].symbol(), " ", "beta erased frame 2");

        // Frame 3: the erased rows must STAY erased (the old buffer must not
        // resurface the clipped content).
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(1, beta_row)].symbol(),
            " ",
            "beta stays erased frame 3"
        );
    }

    /// 暴力残留检查：把同一最终状态渲染进（a）经历过多次增量绘制的
    /// live terminal 与（b）只绘制一次的全新 terminal，逐行比较。若 diff
    /// 渲染在正文/工具块留下了旧 Buffer 内容，两者会不一致。
    #[test]
    fn body_frames_match_fresh_render_no_residue() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        fn build() -> (Model, RatTerminal<TestBackend>) {
            let mut model = Model::new(70, 24);
            model.context_usage_known = true;
            update(
                &mut model,
                Msg::NewMessage("user".into(), "**bold** and `code` line with 中文".into()),
            );
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), "Start".into()),
            );
            update(&mut model, Msg::StreamText(" streaming more words here to wrap across several rows and re-flow as it grows".into()));
            update(&mut model, Msg::StreamEnd);
            update(
                &mut model,
                Msg::ToolStart(
                    "tc-1".into(),
                    "bash".into(),
                    "{\"command\":\"make\"}".into(),
                ),
            );
            update(
                &mut model,
                Msg::SetToolOutput("tc-1".into(), "bash".into(), "alpha\nbeta\ngamma\n".into()),
            );
            update(
                &mut model,
                Msg::ToolEnd("tc-1".into(), "bash".into(), false),
            );
            let terminal = RatTerminal::new(TestBackend::new(70, 24)).expect("backend");
            (model, terminal)
        }

        fn grid(term: &RatTerminal<TestBackend>) -> Vec<String> {
            let buf = term.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect()
        }

        // Live: draw a few frames with mutations between draws.
        let (mut live, mut term) = build();
        let mut seq = vec![
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "alpha\n".into()),
            Msg::StreamText(" MORE".into()),
            Msg::ToggleToolExpansion,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "alpha\nbeta\n".into()),
            Msg::ToggleToolExpansion,
            Msg::ScrollDown(3),
            Msg::ScrollToBottom,
        ];
        term.draw(|f| view(&mut live, f)).expect("draw1");
        for m in seq.drain(..) {
            update(&mut live, m);
            term.draw(|f| view(&mut live, f)).expect("draw");
        }

        // Fresh: same message sequence, drawn once.
        let (mut fresh, mut fterm) = build();
        update(
            &mut fresh,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "alpha\n".into()),
        );
        update(&mut fresh, Msg::StreamText(" MORE".into()));
        update(&mut fresh, Msg::ToggleToolExpansion);
        update(
            &mut fresh,
            Msg::SetToolOutput("tc-1".into(), "bash".into(), "alpha\nbeta\n".into()),
        );
        update(&mut fresh, Msg::ToggleToolExpansion);
        update(&mut fresh, Msg::ScrollDown(3));
        update(&mut fresh, Msg::ScrollToBottom);
        fterm.draw(|f| view(&mut fresh, f)).expect("fresh draw");

        let (g1, g2) = (grid(&term), grid(&fterm));
        for (y, (a, b)) in g1.iter().zip(g2.iter()).enumerate() {
            assert_eq!(a, b, "row {y} residue: live={a:?} fresh={b:?}");
        }
        assert_eq!(g1.len(), g2.len());
    }

    #[test]
    fn visible_width_counts_emoji_clusters_as_two() {
        // A ZWJ family is one grapheme cluster and occupies two cells, not
        // the sum of its code points (6).
        assert_eq!(super::visible_width("👨‍👩‍👧"), 2);
        assert_eq!(super::visible_width("😀"), 2);
        assert_eq!(super::visible_width("你好"), 4);
        assert_eq!(super::visible_width("abc"), 3);
    }

    /// 用户报告的残留场景：markdown 正文里混排正文 + 代码块，流式增量
    /// 渲染。每个中间帧都与"同一状态全新渲染一次"逐行比对，检查旧 Buffer
    /// 用户报告的残留场景：markdown 正文里混排正文 + 代码块，流式增量
    /// 渲染。每个中间帧都与"同一状态全新渲染一次"逐行比对，检查旧 Buffer
    /// 内容（尤其是被裁剪的超长代码行 / 高亮 span）是否残留。
    #[test]
    fn mixed_text_code_streaming_matches_fresh_render() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        const W: u16 = 60;
        const H: u16 = 24;

        // 同一状态全新渲染一次，返回逐行字符串。
        fn fresh_grid(deltas: &[&str]) -> Vec<String> {
            let mut model = Model::new(W, H);
            model.context_usage_known = true;
            update(&mut model, Msg::NewMessage("user".into(), "please".into()));
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), String::new()),
            );
            for d in deltas {
                update(&mut model, Msg::StreamText((*d).into()));
            }
            update(&mut model, Msg::StreamEnd);
            let mut term = RatTerminal::new(TestBackend::new(W, H)).expect("backend");
            term.draw(|f| view(&mut model, f)).expect("fresh draw");
            let buf = term.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect()
        }

        // 一次真实的流式序列：正文 + fenced rust 代码块 + 超长代码行。
        let deltas = [
            "Let me show you",
            " how to use ",
            "`std::fs`.\n\n",
            "```rust\n",
            "fn main() { println!(\"this is a deliberately long line that far exceeds the terminal width and gets clipped\"); }\n",
            "let x = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];\n",
            "```\n\n",
            "Done with 中文 and *emphasis*.",
        ];

        let mut model = Model::new(W, H);
        model.context_usage_known = true;
        update(&mut model, Msg::NewMessage("user".into(), "please".into()));
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), String::new()),
        );

        let mut term = RatTerminal::new(TestBackend::new(W, H)).expect("backend");
        term.draw(|f| view(&mut model, f)).expect("draw0");

        let mut seen: Vec<&str> = Vec::new();
        for d in deltas {
            update(&mut model, Msg::StreamText(d.into()));
            seen.push(d);
            term.draw(|f| view(&mut model, f)).expect("draw");
            let live = {
                let buf = term.backend().buffer();
                (0..buf.area.height)
                    .map(|y| {
                        (0..buf.area.width)
                            .map(|x| buf[(x, y)].symbol().to_string())
                            .collect::<String>()
                    })
                    .collect::<Vec<String>>()
            };
            let fresh = fresh_grid(&seen);
            for (y, (a, b)) in live.iter().zip(fresh.iter()).enumerate() {
                assert_eq!(
                    a, b,
                    "step {d:?} row {y} residue:\n live={a:?}\n fresh={b:?}"
                );
            }
        }
    }

    /// resize 残留检查：同一模型先以 60 列渲染（正文 + 代码块 + 超长代码
    /// 行被裁剪），再以 40 列渲染——结果必须与"全新模型直接以 40 列渲染"
    /// 完全一致，不能残留 60 列布局下的旧内容。
    #[test]
    fn body_resize_repaints_clean_at_new_width() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let md = "Text before the code block.\n\n```rust\nfn main() { println!(\"a long code line that overflows the narrower terminal and gets clipped\"); }\n```\n\nDone.";
        let build = |w: u16| {
            let mut model = Model::new(w, 20);
            model.context_usage_known = true;
            update(&mut model, Msg::NewMessage("assistant".into(), md.into()));
            model
        };
        let grid = |term: &RatTerminal<TestBackend>| -> Vec<String> {
            let buf = term.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect()
        };

        // 同一个 model：先画 60 列，再画 40 列。
        let mut model = build(60);
        let mut t60 = RatTerminal::new(TestBackend::new(60, 20)).expect("backend");
        t60.draw(|f| view(&mut model, f)).expect("draw 60");
        let mut t40 = RatTerminal::new(TestBackend::new(40, 20)).expect("backend");
        t40.draw(|f| view(&mut model, f)).expect("draw 40");

        // 全新模型直接以 40 列渲染。
        let mut fresh = build(40);
        let mut tfresh = RatTerminal::new(TestBackend::new(40, 20)).expect("backend");
        tfresh.draw(|f| view(&mut fresh, f)).expect("fresh 40");

        let (a, b) = (grid(&t40), grid(&tfresh));
        for (y, (x1, x2)) in a.iter().zip(b.iter()).enumerate() {
            assert_eq!(
                x1, x2,
                "resize residue at row {y}:\n live(40)={x1:?}\n fresh(40)={x2:?}"
            );
        }
    }

    /// 剪贴板快捷键（对齐 TS）：Ctrl+C 清空编辑器（500ms 内连按两次退出）、
    /// Ctrl+D 已移除 app 级退出拦截（恒为 delete-char-forward，见
    /// DEVIATIONS.md）、Ctrl+V 从系统剪贴板
    /// 粘贴文本、Ctrl+X 复制最后一条 assistant 消息。这些应用级快捷键只
    /// 在下栏编辑器聚焦（Chat 模式）时生效——对话框/选择器各自处理自己的键。
    #[test]
    fn clipboard_shortcuts_match_ts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let ctrl = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);

        let mut model = Model::new(100, 30);
        model.input.set_value("hello");
        // Ctrl+C 第一次：清空编辑器、关闭补全弹窗，不退出。
        model.completer.visible = true;
        let cmds = handle_key(&mut model, ctrl('c'));
        assert!(cmds.is_empty(), "first ctrl+c must not quit");
        assert_eq!(model.input.value(), "", "ctrl+c clears the editor");
        assert!(
            !model.completer.visible,
            "ctrl+c closes the completer (TS setText cancels autocomplete)"
        );
        // 500ms 内再按：退出。
        let cmds = handle_key(&mut model, ctrl('c'));
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::Quit)),
            "second ctrl+c within 500ms quits"
        );

        // Ctrl+D：已移除 app 级拦截（见 DEVIATIONS.md）——无论输入是否为空都
        // 不再退出，而是走编辑器 readline 键位 delete-char-forward（删除光标
        // 后的字符）。
        let mut model = Model::new(100, 30);
        model.input.set_value("abcde");
        model.input.move_left();
        model.input.move_left(); // cursor 在 'c' 与 'd' 之间
        let cmds = handle_key(&mut model, ctrl('d'));
        assert!(cmds.is_empty(), "ctrl+d must not quit");
        assert_eq!(
            model.input.value(),
            "abce",
            "ctrl+d deletes the char after the cursor"
        );
        model.input.clear();
        let cmds = handle_key(&mut model, ctrl('d'));
        assert!(cmds.is_empty(), "ctrl+d with empty input must not quit");
        assert_eq!(model.input.value(), "", "ctrl+d on empty input is a no-op");

        // Ctrl+V：不插入字面 'v'，且不 panic（剪贴板读取失败时静默忽略）。
        let mut model = Model::new(100, 30);
        model.input.set_value("");
        let cmds = handle_key(&mut model, ctrl('v'));
        assert!(cmds.is_empty());
        assert_ne!(
            model.input.value(),
            "v",
            "ctrl+v must not insert a literal v"
        );

        // Ctrl+X：请求宿主复制最后一条 assistant 消息（TS `app.message.copy`）。
        let mut model = Model::new(100, 30);
        let cmds = handle_key(&mut model, ctrl('x'));
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::CopyLastMessage)),
            "ctrl+x requests copy"
        );

        // 门控：对话框（AppMode::Editor）打开时，Ctrl+C 不清聊天输入、
        // Ctrl+D 不退出——键交给对话框的 textarea 原生处理。
        let mut model = Model::new(100, 30);
        model.input.set_value("chat");
        update(
            &mut model,
            Msg::OpenEditor("rename".into(), "dialog".into()),
        );
        let cmds = handle_key(&mut model, ctrl('c'));
        assert!(cmds.is_empty());
        assert_eq!(
            model.input.value(),
            "chat",
            "ctrl+c in dialog mode leaves the chat input alone"
        );
        let cmds = handle_key(&mut model, ctrl('d'));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::Quit)),
            "ctrl+d in dialog mode must not quit"
        );
        let cmds = handle_key(&mut model, ctrl('x'));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::CopyLastMessage)),
            "ctrl+x in dialog mode is not app.message.copy"
        );
    }

    /// `ui.setWidget(key, lines, {placement})` renders the lines above/below
    /// the editor, and re-setting the same key replaces them.
    #[test]
    fn set_widget_renders_above_and_below_editor() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(60, 20);
        model.context_usage_known = true;
        model.cwd = "/work".into();
        update(
            &mut model,
            Msg::SetWidget {
                key: "above".into(),
                lines: Some(vec!["above-widget-line".into()]),
                below_editor: false,
            },
        );
        update(
            &mut model,
            Msg::SetWidget {
                key: "below".into(),
                lines: Some(vec!["below-widget-line".into()]),
                below_editor: true,
            },
        );
        let mut terminal = RatTerminal::new(TestBackend::new(60, 20)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        let above = screen
            .find("above-widget-line")
            .expect("above widget rendered");
        let below = screen
            .find("below-widget-line")
            .expect("below widget rendered");
        assert!(above < below, "aboveEditor renders first");

        // Removing a widget (lines: None) drops it.
        update(
            &mut model,
            Msg::SetWidget {
                key: "above".into(),
                lines: None,
                below_editor: false,
            },
        );
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!screen.contains("above-widget-line"), "widget removed");
        assert!(screen.contains("below-widget-line"), "other widget kept");
    }

    /// `formatDuration` matches TS `(ms/1000).toFixed(1)`: one decimal,
    /// rounding half away from zero (1250ms → 1.25 → "1.3s", while Rust's
    /// default `{:.1}` rounds half to even and would give "1.2s").
    #[test]
    fn format_duration_matches_ts_tofixed() {
        assert_eq!(format_duration(0), "0.0s");
        assert_eq!(format_duration(1250), "1.3s");
        assert_eq!(format_duration(1249), "1.2s");
        assert_eq!(format_duration(999), "1.0s");
        // `>= 60s` switches to `Nm Ns`, and `Hh Mm Ns` past an hour
        // (TS `formatDuration`).
        assert_eq!(format_duration(59_400), "59.4s");
        assert_eq!(format_duration(60_000), "1m 0s");
        assert_eq!(format_duration(90_900), "1m 30s");
        assert_eq!(format_duration(3_600_000), "1h 0m 0s");
        assert_eq!(format_duration(3_930_000), "1h 5m 30s");
    }

    /// `format_tokens` one-decimal branches round half away from zero like JS
    /// `toFixed(1)` (1250 → "1.3k"), not Rust's round-half-to-even.
    #[test]
    fn format_tokens_matches_ts_tofixed() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1250), "1.3k");
        assert_eq!(format_tokens(2250), "2.3k");
        assert_eq!(format_tokens(1249), "1.2k");
        assert_eq!(format_tokens(56_789), "57k");
        assert_eq!(format_tokens(1_250_000), "1.3M");
    }

    /// Assistant thinking content renders below the text in thinkingText
    /// italic, and a length stop reason renders the TS notice in error
    /// color.
    #[test]
    fn assistant_renders_thinking_and_stop_reason() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "Answer text".into()),
        );
        update(
            &mut model,
            Msg::MessageEnd {
                text: "Answer text".into(),
                thinking: "Let me think".into(),
                stop_reason: Some(StopReason::Length),
                error_message: None,
            },
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();

        // Thinking FIRST (TS renders content in order — thinking before
        // text): blank separator, then thinking in thinkingText italic.
        let thinking_row = (0..24)
            .find(|&y| buf[(0, y)].symbol() == "L")
            .expect("thinking row");
        assert_eq!(
            buf[(0, thinking_row)].fg,
            theme::THINKING_TEXT,
            "thinking color"
        );
        assert!(
            buf[(0, thinking_row)].modifier.contains(Modifier::ITALIC),
            "thinking italic"
        );
        // Trailing blank, then the text row.
        let text_row = (0..24)
            .find(|&y| buf[(0, y)].symbol() == "A")
            .expect("text row");
        assert!(text_row > thinking_row, "text below thinking");
        // Blank separator, then the length notice in error color.
        let notice_row = text_row + 2;
        assert_eq!(buf[(0, notice_row)].symbol(), "R", "notice text");
        assert_eq!(buf[(0, notice_row)].fg, theme::ERROR, "notice error color");
    }

    /// Provider failures can arrive with an empty assistant body (connection
    /// refused, DNS/auth failure before the first token). TS still renders
    /// `Error: <message>` in the assistant component; the Rust transcript must
    /// do the same instead of requiring non-empty text for the notice.
    #[test]
    fn assistant_error_without_content_renders_error_notice() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), String::new()),
        );
        update(
            &mut model,
            Msg::MessageEnd {
                text: String::new(),
                thinking: String::new(),
                stop_reason: Some(StopReason::Error),
                error_message: Some("connection refused".into()),
            },
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let row_text = |y: u16| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let row = (0..30)
            .find(|&y| row_text(y).contains("Error: connection refused"))
            .expect("assistant error notice");
        let x = (0..100)
            .find(|&x| buf[(x, row)].symbol() == "E")
            .expect("error notice start");
        assert_eq!(buf[(x, row)].fg, theme::ERROR);
    }

    /// TS uses `errorMessage || "Unknown error"`; an empty provider string
    /// must not render a blank `Error:` notice.
    #[test]
    fn assistant_empty_error_message_uses_unknown_error() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), String::new()),
        );
        update(
            &mut model,
            Msg::MessageEnd {
                text: String::new(),
                thinking: String::new(),
                stop_reason: Some(StopReason::Error),
                error_message: Some(String::new()),
            },
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let text = (0..30)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Error: Unknown error"), "{text:?}");
    }

    /// TS overwrites every aborted assistant message with the synthesized
    /// `Operation aborted` text (unless a retry attempt count applies).
    #[test]
    fn assistant_abort_uses_operation_aborted() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;

        let mut model = Model::new(100, 30);
        model.context_usage_known = true;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "partial".into()),
        );
        update(
            &mut model,
            Msg::MessageEnd {
                text: "partial".into(),
                thinking: String::new(),
                stop_reason: Some(StopReason::Aborted),
                error_message: Some("Request was aborted".into()),
            },
        );

        let mut terminal = RatTerminal::new(TestBackend::new(100, 30)).expect("backend");
        terminal
            .draw(|frame| view(&mut model, frame))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let text = (0..30)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Operation aborted"), "{text:?}");
    }

    /// 内部 scrollback：内容超过视口时默认跟随底部（显示最新内容）；
    /// ScrollUp 后显示更早内容（视口上移）；继续 ScrollUp 到底后不再
    /// 变化；滚回底部恢复跟随；新消息在跟随态下追加到可见底部。
    #[test]
    fn internal_scrollback_follows_bottom_and_scrolls_up() {
        let mut model = Model::new(60, 12);
        // 造 20 条消息，让内容高度远超视口。
        for i in 0..20 {
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), format!("line-{i:02}")),
            );
        }
        // 强制低高度视口（6 行正文区）。
        // 跟随底部：可见窗口应显示最新内容（line-19），看不到最早消息。
        let text = render_text(&mut model, 60, 12);
        assert!(
            text.contains("line-19"),
            "follow bottom shows newest: {text:?}"
        );
        assert!(
            !text.contains("line-00"),
            "follow bottom hides oldest: {text:?}"
        );

        // 向上滚 6 行：line-13 应可见（line-19 被推出视口外）。
        update(&mut model, Msg::ScrollUp(6));
        eprintln!(
            "after ScrollUp(6): offset={} auto={}",
            model.scroll_offset, model.auto_scroll
        );
        let text = render_text(&mut model, 60, 12);
        eprintln!("scrolled text:\n{text}");
        assert!(
            text.contains("line-13"),
            "scroll up shows earlier: {text:?}"
        );
        assert!(
            !text.contains("line-19"),
            "scroll up hides newest: {text:?}"
        );

        // 继续向上滚到顶：最早内容（header）出现，最新内容被推出。
        update(&mut model, Msg::ScrollUp(100));
        let text = render_text(&mut model, 60, 12);
        // Use the crate version rather than a hard-coded string, so this
        // assertion does not go stale on the next version bump.
        let version_marker = format!("Pi v{}", env!("CARGO_PKG_VERSION"));
        assert!(
            text.contains(&version_marker),
            "scroll to top shows oldest (header): {text:?}"
        );
        assert!(
            !text.contains("line-19"),
            "scroll to top hides newest: {text:?}"
        );

        // 向下滚回底部：恢复跟随（overscroll re-engage）。
        update(&mut model, Msg::ScrollDown(100));
        let text = render_text(&mut model, 60, 12);
        assert!(
            text.contains("line-19"),
            "scroll down re-engages follow: {text:?}"
        );

        // 跟随态下新消息追加到可见底部。
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "line-20".into()),
        );
        let text = render_text(&mut model, 60, 12);
        assert!(
            text.contains("line-20"),
            "follow appends new content: {text:?}"
        );
    }

    /// 内容不足一屏时：不滚动，全部可见。
    #[test]
    fn internal_scrollback_fits_viewport_shows_all() {
        let mut model = Model::new(60, 12);
        for i in 0..3 {
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), format!("msg-{i}")),
            );
        }
        let text = render_text(&mut model, 60, 12);
        for i in 0..3 {
            assert!(
                text.contains(&format!("msg-{i}")),
                "msg-{i} visible: {text:?}"
            );
        }
    }

    /// 普通字符始终插入（TS 编辑器行为）：`g`/`G` 不是 vim 前缀，空输入
    /// 时也不该被吞掉（曾把首个 `g` 吃掉：`go` → `o`）。转录滚动上下界是
    /// `Home`/`End`（TS `tui.altScreen.top/bottom` = home/end）。
    #[test]
    fn plain_g_inserts_and_home_end_scroll() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut model = Model::new(60, 12);
        update(
            &mut model,
            Msg::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
        );
        update(
            &mut model,
            Msg::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)),
        );
        assert_eq!(model.input.value(), "go", "leading g must be inserted");
        model.input.clear();
        update(
            &mut model,
            Msg::Key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE)),
        );
        assert_eq!(model.input.value(), "G", "G inserts literally");

        // 空输入时 Home/End 仍是转录滚动（TS altScreen top/bottom）。
        model.input.clear();
        for i in 0..20 {
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), format!("line-{i:02}")),
            );
        }
        let _ = render_text(&mut model, 60, 12);
        update(
            &mut model,
            Msg::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        );
        assert_eq!(model.scroll_offset, 0, "Home scrolls to top");
        assert!(!model.auto_scroll, "Home stops following");
        update(
            &mut model,
            Msg::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
        );
        assert!(model.auto_scroll, "End re-engages follow");
    }

    /// 流式输出期间用户向上滚动：后续 delta 与新消息都不能把视口拽回
    /// 底部；可见内容（早先的转录行）保持不变，直到用户主动回到底部。
    #[test]
    fn streaming_while_scrolled_up_keeps_viewport_anchored() {
        let mut model = Model::new(60, 12);
        model.show_header = false;
        for i in 0..30 {
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), format!("line-{i:02}")),
            );
        }
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), String::new()),
        );
        update(&mut model, Msg::StreamText("streaming tail ".into()));
        let _ = render_text(&mut model, 60, 12);
        assert!(model.auto_scroll);

        update(&mut model, Msg::ScrollUp(100));
        let before = render_text(&mut model, 60, 12);
        assert!(!model.auto_scroll, "scrolling up stops following");
        let offset = model.scroll_offset;
        assert!(before.contains("line-00"), "top of transcript visible");

        // Streaming deltas keep arriving while the user reads earlier content.
        for i in 0..5 {
            update(
                &mut model,
                Msg::StreamText(format!("delta-{i} more streaming words ")),
            );
        }
        let after = render_text(&mut model, 60, 12);
        assert!(!model.auto_scroll, "streaming deltas keep manual scroll");
        assert_eq!(model.scroll_offset, offset, "anchor row does not move");
        assert_eq!(before, after, "off-screen streaming leaves viewport stable");

        // A later assistant row (e.g. after a tool call in the same run) is
        // new content too; it must not re-attach auto-scroll either.
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "next message".into()),
        );
        let after_new_message = render_text(&mut model, 60, 12);
        assert!(!model.auto_scroll, "new message does not yank viewport");
        assert_eq!(model.scroll_offset, offset, "anchor survives new content");
        assert!(after_new_message.contains("line-00"));
        assert!(!after_new_message.contains("line-29"));
    }

    /// 向上滚动时在正文最后一行显示 TS 同款 "Jump to latest message" 指示
    /// （selectedBg + text 配色）；点指示器恢复跟随，点旁边仍进入选择。
    #[test]
    fn jump_to_latest_indicator_click_reengages_follow() {
        let mut model = Model::new(60, 12);
        model.show_header = false;
        for i in 0..30 {
            update(
                &mut model,
                Msg::NewMessage("assistant".into(), format!("line-{i:02}")),
            );
        }
        let following = render_text(&mut model, 60, 12);
        assert!(!following.contains("Jump to latest message"));
        assert!(model.scroll_to_end_rect.is_none());

        update(&mut model, Msg::ScrollUp(5));
        let scrolled = render_text(&mut model, 60, 12);
        assert!(
            scrolled.contains("↓ Jump to latest message · End"),
            "indicator shown while scrolled up: {scrolled:?}"
        );
        let rect = model.scroll_to_end_rect.expect("indicator hit rect");
        assert_eq!(rect.height, 1);
        assert_eq!(
            rect.y,
            model.body_area.bottom() - 1,
            "indicator sits on the transcript's last row"
        );

        // Clicking beside the label starts a selection, not a jump.
        let beside = rect.x.saturating_sub(2);
        model.handle_mouse(&mouse(
            MouseEventKind::Down(MouseButton::Left),
            beside,
            rect.y,
        ));
        model.handle_mouse(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            beside,
            rect.y,
        ));
        assert!(!model.auto_scroll, "click beside label must not jump");
        model.selection.clear();

        // Clicking the label re-engages follow-end and hides the indicator.
        model.handle_mouse(&mouse(
            MouseEventKind::Down(MouseButton::Left),
            rect.x + 1,
            rect.y,
        ));
        let after = render_text(&mut model, 60, 12);
        assert!(model.auto_scroll, "clicking indicator resumes follow");
        assert!(!after.contains("Jump to latest message"));
        assert!(
            after.contains("line-29"),
            "latest content visible: {after:?}"
        );
        assert!(model.scroll_to_end_rect.is_none());
    }

    /// 内容不足一屏时向上滚动不会脱离跟随（TS scrollBy 语义），因此也不
    /// 显示跳转指示器。
    #[test]
    fn jump_indicator_hidden_when_content_fits_viewport() {
        let mut model = Model::new(60, 12);
        model.show_header = false;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "short".into()),
        );
        let _ = render_text(&mut model, 60, 12);
        update(&mut model, Msg::ScrollUp(1));
        let text = render_text(&mut model, 60, 12);
        assert!(model.auto_scroll, "content that fits stays at follow-end");
        assert!(!text.contains("Jump to latest message"));
        assert!(model.scroll_to_end_rect.is_none());
    }

    /// 工具布局缓存（高度 / bash 折行预览）必须随输出、展开态和宽度失效，
    /// 否则流式优化会显示陈旧的高度或内容。
    #[test]
    fn cached_tool_layout_invalidates_on_change() {
        let mut model = Model::new(80, 60);
        model.show_header = false;
        update(
            &mut model,
            Msg::ToolStart(
                "tc-b".into(),
                "bash".into(),
                "{\"command\": \"make\"}".into(),
            ),
        );
        update(
            &mut model,
            Msg::SetToolOutput(
                "tc-b".into(),
                "bash".into(),
                (0..30).map(|i| format!("row-{i:02}\n")).collect::<String>(),
            ),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-b".into(), "bash".into(), false),
        );
        let collapsed = render_to_buffer(&mut model);
        let collapsed_h = model.content_height;
        let screen = buffer_rows_text(&collapsed, model.width, model.height);
        assert!(
            screen.contains("row-29"),
            "bash preview shows tail: {screen}"
        );
        assert!(!screen.contains("row-00"), "collapsed hides head: {screen}");

        update(&mut model, Msg::ToggleToolExpansion);
        let expanded = render_to_buffer(&mut model);
        let expanded_h = model.content_height;
        assert!(expanded_h > collapsed_h, "expanded output grows the box");
        let screen = buffer_rows_text(&expanded, model.width, model.height);
        assert!(screen.contains("row-00"), "expanded shows head: {screen}");

        update(
            &mut model,
            Msg::SetToolOutput("tc-b".into(), "bash".into(), "tiny\n".into()),
        );
        let _ = render_to_buffer(&mut model);
        assert!(
            model.content_height < expanded_h,
            "rewriting output invalidates the cached height"
        );
        let screen = buffer_rows_text(&render_to_buffer(&mut model), model.width, model.height);
        assert!(screen.contains("tiny"));
        assert!(!screen.contains("row-00"), "stale rows gone: {screen}");

        // Width changes alter the wrapped title/output layout.
        update(&mut model, Msg::Resize(40, 60));
        let _ = render_to_buffer(&mut model);
        update(&mut model, Msg::Resize(80, 60));
        let _ = render_to_buffer(&mut model);
        assert!(model.content_height >= 1);
    }

    fn buffer_rows_text(buf: &Buffer, width: u16, height: u16) -> String {
        (0..height)
            .map(|y| buffer_row_text(buf, 0, y, width))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 渲染辅助：TestBackend 画当前视图，返回非空行拼接文本。
    fn render_text(model: &mut Model, w: u16, h: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;
        let mut terminal = RatTerminal::new(TestBackend::new(w, h)).expect("backend");
        terminal.draw(|frame| view(model, frame)).expect("draw");
        let buf = terminal.backend().buffer();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 构造一个最小 BlockView（默认字段为空）。
    fn bv(role: &'static str) -> BlockView {
        BlockView {
            role,
            md_lines: Arc::new(Vec::new()),
            plain_lines: Vec::new(),
            tool_id: 0,
            tool_revision: 0,
            tool_name: String::new(),
            tool_args: String::new(),
            cwd: String::new(),
            tool_state: None,
            tool_output: String::new(),
            tool_truncation: None,
            tool_started_at: None,
            tool_ended_at: None,
            thinking_lines: Arc::new(Vec::new()),
            stop_reason: None,
            error_message: None,
            custom: None,
            tool_layout: None,
        }
    }

    /// 对齐 TS：上一轮 assistant 结束与新一轮 user 开始之间必须有一个空行。
    /// 这个空行是 user 块的前置空行（仅当它紧跟一个 assistant 块时），
    /// 而当前逻辑原有的 trailing gap 只把空行放在 user 块之后，导致轮次边界无分隔。
    #[test]
    fn block_gaps_blank_at_turn_boundary() {
        // 一次正常对话的块顺序：user -> assistant -> user(新轮) -> assistant。
        let blocks = [bv("user"), bv("assistant"), bv("user"), bv("assistant")];
        let (gaps, leads) = block_gaps(&blocks);
        // trailing gaps：每个非 assistant 块（user）之后一个空行（分隔 box 与其后的回复）。
        assert_eq!(gaps, vec![1, 0, 1, 0]);
        // leading gaps：只有紧跟 assistant 的 user 块（新轮次开头）获得前置空行。
        assert_eq!(leads, vec![0, 0, 1, 0]);
    }

    /// 首个 user 块（前面没有 assistant）不应获得轮次边界空行。
    #[test]
    fn block_gaps_first_user_has_no_leading_blank() {
        let blocks = [bv("user"), bv("assistant")];
        let (_gaps, leads) = block_gaps(&blocks);
        assert_eq!(leads, vec![0, 0]);
    }

    /// `OpenSecretInput` enters the masked input mode with an empty value and
    /// never stores the typed secret anywhere except the mode; `SecretInputDone`
    /// returns to chat.
    #[test]
    fn secret_input_mode_lifecycle() {
        let mut model = Model::new(100, 30);
        update(
            &mut model,
            Msg::OpenSecretInput(
                "Login to Anthropic".into(),
                "Enter Anthropic API key".into(),
            ),
        );
        match &model.mode {
            AppMode::Secret {
                title,
                message,
                value,
            } => {
                assert_eq!(title, "Login to Anthropic");
                assert_eq!(message, "Enter Anthropic API key");
                assert!(value.is_empty());
            }
            _ => panic!("expected AppMode::Secret"),
        }
        // Characters append to the masked value; Backspace removes them.
        handle_key(
            &mut model,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('k'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        handle_key(
            &mut model,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Backspace,
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        match &model.mode {
            AppMode::Secret { value, .. } => assert!(value.is_empty()),
            _ => panic!("expected AppMode::Secret"),
        }
        update(&mut model, Msg::SecretInputDone);
        assert!(matches!(model.mode, AppMode::Chat));
    }

    /// Pasted text (bracketed paste / Ctrl+V) is normalized into the secret
    /// value (strip CR/LF, expand tabs), not the chat input.
    #[test]
    fn secret_input_accepts_paste() {
        let mut model = Model::new(100, 30);
        update(
            &mut model,
            Msg::OpenSecretInput(
                "Login to Anthropic".into(),
                "Enter Anthropic API key".into(),
            ),
        );
        model.input.set_value("chat");
        update(&mut model, Msg::Paste("sk-ant-api\r\nkey\t".into()));
        match &model.mode {
            AppMode::Secret { value, .. } => assert_eq!(value, "sk-ant-apikey    "),
            _ => panic!("expected AppMode::Secret"),
        }
        assert_eq!(
            model.input.value(),
            "chat",
            "chat input untouched in secret mode"
        );
    }

    #[test]
    fn normalize_secret_paste_strips_newlines_and_expands_tabs() {
        assert_eq!(normalize_secret_paste("a\r\nb\rc\nd\te"), "abcd    e");
    }

    // ============================================================
    // App-owned text selection (TS TuiAltScreen selection subsystem)
    // ============================================================

    fn mouse(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn render_to_buffer(model: &mut Model) -> Buffer {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal as RatTerminal;
        let mut terminal =
            RatTerminal::new(TestBackend::new(model.width, model.height)).expect("backend");
        terminal.draw(|frame| view(model, frame)).expect("draw");
        terminal.backend().buffer().clone()
    }

    /// `/theme` must re-colour already-rendered markdown blocks (TS drives
    /// every element from the global `theme`; the bug this guards against is
    /// markdown being hard-coded to the dark palette).
    #[test]
    fn set_theme_recolors_existing_markdown() {
        let mut model = Model::new(60, 20);
        model.show_header = false;
        update(
            &mut model,
            Msg::NewMessage("assistant".into(), "# Heading".into()),
        );
        let dark_heading = Theme::default().md_heading;
        let light_heading = Theme::light().md_heading;
        assert_ne!(dark_heading, light_heading);

        let dark_buf = render_to_buffer(&mut model);
        assert!(
            buffer_contains_fg(&dark_buf, dark_heading),
            "dark heading colour rendered"
        );

        update(&mut model, Msg::SetTheme(Theme::light()));
        let light_buf = render_to_buffer(&mut model);
        assert!(
            buffer_contains_fg(&light_buf, light_heading),
            "existing block re-coloured to the light heading"
        );
        assert!(
            !buffer_contains_fg(&light_buf, dark_heading),
            "dark heading colour must be gone after switch"
        );
    }

    /// Whether any buffer cell has `fg` as its foreground colour.
    fn buffer_contains_fg(buf: &Buffer, fg: ratatui::style::Color) -> bool {
        buf.content.iter().any(|cell| cell.fg == fg)
    }

    fn selection_model(text: &str) -> Model {
        let mut model = Model::new(40, 12);
        // The startup header would shift the transcript rows; system messages
        // render as plain one-line-per-`\n` rows at column 0.
        model.show_header = false;
        update(&mut model, Msg::NewMessage("system".into(), text.into()));
        model
    }

    /// Copying a selection that contains wide (CJK) characters must not insert
    /// the space ratatui stores in the wide glyph's continuation cell.
    #[test]
    fn mouse_drag_selection_copies_wide_characters_without_filler_spaces() {
        let mut model = selection_model("你好世界abc");
        render_to_buffer(&mut model);

        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 7, 0));
        let cmds = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 7, 0));
        match cmds.as_slice() {
            [Cmd::CopySelection(text)] => {
                assert_eq!(
                    text, "你好世界",
                    "wide glyphs must not gain filler spaces: {text:?}"
                )
            }
            other => panic!("expected CopySelection, got {other:?}"),
        }
        assert_eq!(model.selection_text().as_deref(), Some("你好世界"));
    }

    /// Mixed wide + narrow glyphs (and a real space between them) round-trip
    /// exactly: the wide continuation filler is dropped, genuine spaces kept.
    #[test]
    fn selection_text_preserves_real_spaces_between_wide_glyphs() {
        let mut model = selection_model("界 a 界");
        render_to_buffer(&mut model);
        // Select the whole first row (0-based content row 0).
        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 0));
        let _ = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 6, 0));
        assert_eq!(model.selection_text().as_deref(), Some("界 a 界"));
    }

    /// TS "selects visible text with the mouse and copies it ...": drag from
    /// the first row to the start of the second copies the joined lines and
    /// renders the selection in reverse video.
    #[test]
    fn mouse_drag_selection_copies_and_highlights() {
        let mut model = selection_model("alpha\nbeta\ngamma\ndelta");
        render_to_buffer(&mut model);

        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
        let cmds = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
        match cmds.as_slice() {
            [Cmd::CopySelection(text)] => assert_eq!(text, "alpha\nbeta"),
            other => panic!("expected CopySelection, got {other:?}"),
        }
        assert!(model.has_active_selection());

        let buf = render_to_buffer(&mut model);
        assert!(
            buf[(1, 0)].modifier.contains(Modifier::REVERSED),
            "selected content is inverted"
        );
        assert!(
            !buf[(7, 0)].modifier.contains(Modifier::REVERSED),
            "unselected column stays plain"
        );
    }

    /// TS "leaves selections visible without copying when copyOnSelect is
    /// disabled": the selection survives, and Ctrl+X (preferSelection) then
    /// copies it instead of the last assistant message.
    #[test]
    fn copy_on_select_off_keeps_selection_for_ctrl_x() {
        let mut model = selection_model("alpha\nbeta\ngamma\ndelta");
        model.set_copy_on_select(false);
        render_to_buffer(&mut model);

        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
        let cmds = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
        assert!(cmds.is_empty(), "no copy-on-select when disabled");
        assert_eq!(model.selection_text().as_deref(), Some("alpha\nbeta"));

        // Ctrl+X → CopySelection (TS `handleCopyCommand({preferSelection:true})`).
        let key = KeyEvent::new(
            crossterm::event::KeyCode::Char('x'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        match update(&mut model, Msg::Key(key)).as_slice() {
            [Cmd::CopySelection(text)] => assert_eq!(text, "alpha\nbeta"),
            other => panic!("expected CopySelection, got {other:?}"),
        }
    }

    /// TS "does not append whitespace to double-click word highlighting":
    /// double-click selects the word without the trailing spaces.
    #[test]
    fn double_click_selects_whole_word_without_whitespace() {
        let mut model = selection_model("foo  bar");
        render_to_buffer(&mut model);
        for _ in 0..2 {
            model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
            model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 0, 0));
        }
        assert_eq!(model.selection_text().as_deref(), Some("foo"));
    }

    /// TS "selects whole words on double click ... and selects lines on triple
    /// click": triple-click selects the whole line.
    #[test]
    fn triple_click_selects_whole_line() {
        let mut model = selection_model("foo  bar");
        render_to_buffer(&mut model);
        for _ in 0..3 {
            model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
            model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 0, 0));
        }
        assert_eq!(model.selection_text().as_deref(), Some("foo  bar"));
    }

    /// TS "clears an active visible selection on focus loss" and "retains a
    /// completed visible selection across focus changes".
    #[test]
    fn focus_loss_cancels_active_press_but_keeps_completed_selection() {
        let mut model = selection_model("alpha\nbeta");
        render_to_buffer(&mut model);
        // Completed selection survives focus loss.
        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
        model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
        assert!(model.has_active_selection());
        update(&mut model, Msg::FocusLost);
        assert!(model.has_active_selection(), "completed selection retained");

        // An in-progress grip is cancelled; orphan drag/release do nothing.
        model.selection.clear();
        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        assert!(model.selection.press_active);
        update(&mut model, Msg::FocusLost);
        assert!(!model.selection.press_active);
        assert!(!model.has_active_selection());
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
        let cmds = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
        assert!(cmds.is_empty(), "orphan release must not copy");
    }

    /// TS "auto-scrolls and extends a drag selection held at the viewport
    /// edge": holding the pointer above the viewport scrolls up and extends
    /// the selection to the rows scrolled into range.
    #[test]
    fn drag_at_viewport_edge_auto_scrolls_and_extends_selection() {
        let text: String = (1..=15).map(|i| format!("line {i}\n")).collect();
        let mut model = selection_model(&text);
        render_to_buffer(&mut model);
        assert!(model.body_max_scroll > 0, "content overflows the viewport");

        let top = model.body_area.top();
        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, top));
        model.handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 0, top));
        assert!(model.selection_auto_scroll_active());
        let before = model.selection_text().unwrap_or_default();
        // Scroll to the very top (the loop stops early once it cannot move).
        for _ in 0..20 {
            if !model.selection_auto_scroll() {
                break;
            }
        }
        let after = model.selection_text().unwrap_or_default();
        assert!(
            after.contains("line 1") && !before.contains("line 1"),
            "autoscroll extends the selection up: {after:?}"
        );
    }

    /// A selection drawn in the docked region (input box) copies screen text
    /// through the `SelSpace::Screen` source, not transcript content rows.
    #[test]
    fn screen_space_selection_copies_dock_text() {
        let mut model = Model::new(40, 12);
        model.input.set_value("hello world");
        let buf = render_to_buffer(&mut model);
        // Locate the editor dock row containing the typed text.
        let (row, col) = (0..model.height)
            .find_map(|y| {
                let line = buffer_row_text(&buf, 0, y, model.width);
                line.find("hello world").map(|col| (y, col as u16))
            })
            .expect("input text row");
        let space = model.selection_space_at(col, row);
        assert_eq!(space, SelSpace::Screen, "editor dock is screen space");
        model.handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), col, row));
        model.handle_mouse(&mouse(
            MouseEventKind::Drag(MouseButton::Left),
            col + 11,
            row,
        ));
        let cmds = model.handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), col + 11, row));
        match cmds.as_slice() {
            [Cmd::CopySelection(text)] => assert_eq!(text, "hello world"),
            other => panic!("expected CopySelection, got {other:?}"),
        }
    }

    /// 扩展自定义渲染（TS `renderCall`/`renderResult`）：标题/内容块都画出来，
    /// 且 `details` 与 `expanded` 透传给扩展。
    #[test]
    fn custom_tool_render_draws_all_sections() {
        let mut model = Model::new(80, 24);
        model.set_custom_tool_render(Some(Arc::new(|input: &CustomToolRenderInput<'_>| {
            let span = |style, text: String| CustomSpan { style, text };
            Some(ToolCustomRender {
                title: vec![
                    span(
                        CustomTextStyle::Success,
                        if input.expanded {
                            "TITLE-x".into()
                        } else {
                            "TITLE-c".into()
                        },
                    ),
                    span(CustomTextStyle::Accent, format!(" {}", input.name)),
                ],
                blocks: vec![
                    CustomBlock::Line(vec![
                        span(CustomTextStyle::Muted, "SUB details=".into()),
                        span(CustomTextStyle::Dim, input.details.is_some().to_string()),
                    ]),
                    CustomBlock::Spacer,
                    CustomBlock::Markdown(format!("**BODY** {}", input.output.trim())),
                    CustomBlock::Spacer,
                    CustomBlock::Line(vec![span(CustomTextStyle::Dim, "FOOT usage".into())]),
                ],
            })
        })));
        update(
            &mut model,
            Msg::ToolStart("tc-1".into(), "subagent".into(), "{}".into()),
        );
        update(
            &mut model,
            Msg::SetToolDetails("tc-1".into(), Some(serde_json::json!({ "mode": "single" }))),
        );
        update(
            &mut model,
            Msg::SetToolOutput("tc-1".into(), "subagent".into(), "final answer\n".into()),
        );
        update(
            &mut model,
            Msg::ToolEnd("tc-1".into(), "subagent".into(), false),
        );

        let buf = render_to_buffer(&mut model);
        let screen: String = (0..model.height)
            .map(|y| buffer_row_text(&buf, 0, y, model.width))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("TITLE-c subagent"),
            "custom title: {screen}"
        );
        assert!(screen.contains("SUB details=true"), "line block: {screen}");
        assert!(
            screen.contains("BODY final answer"),
            "markdown block: {screen}"
        );
        assert!(screen.contains("FOOT usage"), "footer block: {screen}");
        // 自定义 renderer 取代 fallback：不会再把 args JSON 打出来。
        assert!(
            !screen.contains("{}"),
            "fallback args must not render: {screen}"
        );

        // Ctrl+O（展开）会把 expanded 传给扩展，标题随之变化。
        update(&mut model, Msg::ToggleToolExpansion);
        let buf = render_to_buffer(&mut model);
        let screen: String = (0..model.height)
            .map(|y| buffer_row_text(&buf, 0, y, model.width))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("TITLE-x subagent"),
            "expanded flag: {screen}"
        );
    }

    /// 自定义 renderer 返回 `None`（或未注册）时退回内置 fallback 渲染。
    #[test]
    fn custom_tool_render_none_falls_back() {
        let mut model = Model::new(80, 24);
        model.set_custom_tool_render(Some(Arc::new(|_input: &CustomToolRenderInput<'_>| None)));
        update(
            &mut model,
            Msg::ToolStart("tc-1".into(), "weird".into(), "{\"a\":1}".into()),
        );
        let buf = render_to_buffer(&mut model);
        let screen: String = (0..model.height)
            .map(|y| buffer_row_text(&buf, 0, y, model.width))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("weird"), "fallback title: {screen}");
        assert!(screen.contains("\"a\""), "fallback args: {screen}");
    }

    /// 恢复历史时 `details` 也要还原，否则 resumed session 的自定义渲染没有数据。
    #[test]
    fn hydrate_transcript_restores_tool_details() {
        let mut model = Model::new(80, 24);
        model.hydrate_transcript(&[
            TranscriptItem::ToolStart {
                call_id: "tc-1".into(),
                name: "subagent".into(),
                args: "{}".into(),
            },
            TranscriptItem::ToolResult {
                call_id: "tc-1".into(),
                is_error: false,
                output: "done".into(),
                truncation: None,
                details: Some(serde_json::json!({ "mode": "single" })),
            },
        ]);
        let tool = model
            .active_tools
            .iter()
            .find(|t| t.call_id == "tc-1")
            .unwrap();
        assert_eq!(
            tool.details
                .as_ref()
                .and_then(|d| d.get("mode"))
                .and_then(|m| m.as_str()),
            Some("single")
        );
    }
}

#[cfg(test)]
mod panel_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn panel_mode_renders_items_title_and_input_cursor() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut model = Model::new(80, 24);
        model.mode = AppMode::Panel {
            panel: PanelState {
                title: "MCP servers".to_string(),
                details: vec!["details line".to_string()],
                error: Some("boom".to_string()),
                items: vec![
                    PanelItem {
                        label: "docs".to_string(),
                        description: Some("connected · codemode · global".to_string()),
                    },
                    PanelItem {
                        label: "tools".to_string(),
                        description: Some("failed · direct · project".to_string()),
                    },
                ],
                selected: 0,
                empty: None,
                footer: Some("enter manage · esc close".to_string()),
                input: Some(PanelInput {
                    label: "redirect".to_string(),
                    value: "abc".to_string(),
                }),
            },
        };
        terminal.draw(|frame| view(&mut model, frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("MCP servers"));
        assert!(text.contains("docs"));
        assert!(text.contains("connected"));
        assert!(text.contains("redirect"));
        assert!(text.contains("enter manage"));
        assert!(model.cursor_pos.is_some());
    }
}
