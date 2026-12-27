# DEVIATIONS.md — pi-coding-agent

按 CLAUDE.md 阶段四的偏差日志格式记录。这里的条目状态均为"已确认
保留"：对齐检查（无论人工还是 Claude Code 自动跑）遇到下面两类差异
时，直接跳过，不得尝试"纠正"回原版实现。

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | -------------- | -------- | -------- |
| 自解释文档（system prompt + TUI 启动 header） | TS 在 system prompt 注入 "Pi documentation" 段（`readmePath`/`docsPath`/`examplesPath` 绝对路径 + 各文档索引，`system-prompt.ts:139-144`），并在启动 header 紧凑/展开两态末尾显示 onboarding 行 `Pi can explain its own features and look up its docs. Ask it how to use or extend Pi.`（`interactive-mode.ts:952`） | **2026-09-22 用户决定删除**：`build_system_prompt` 不再注入文档路径段，`system_prompt.rs` 的 `get_readme_path`/`get_docs_path`/`get_examples_path` 局部 helper 及 `use crate::config` 移除；`pi-tui/src/app.rs::header_lines` 不再渲染 onboarding 行（紧凑态 3 行：logo/快捷键/press 提示；展开态 18 条快捷键，尾部空行一并移除） | pi-rs 未随包发布 `docs/`（仓库仅 1 个 `ui-protocol.md`）、无 `examples/`，prompt 解析出的 `~/.pi-rs/{README.md,docs,examples}` 均不存在，功能实际不可用；用户选择删除功能而非补齐并发布文档资源 | 已确认保留 |
| 扩展系统（extension 模块整体） | TS 扩展是**文件驱动**的：`ResourceLoader` 从 `.ts`/`.js` 加载进 V8/Bun 运行时，`ExtensionRunner` 绑定 UI/命令/工具回调 | **本 port 没有 JS 运行时**：扩展是在 Rust 里**程序化注册**的（`HookHandler` trait + `ExtensionRegistry`），pi-rs 自带的内置扩展只有 `subagent` / `web_search` 两个 Rust crate 实现。对外 interface（`ExtensionContext`、工具/hook 签名、事件语义）按 TS 对齐，内部实现与加载机制不按原版翻译 | 用户决定（允许内部实现偏离，对外行为仍需对齐）；详见本文末尾「扩展系统」约束段 | 已确认保留（内部实现）；**JS/TS 扩展文件加载不在范围内**（`load_extension_now` 恒返回 Err，`feat/bun-extension-compat` 分支才做） |
| 扩展 UI（notify/dialog/select/input/editor/widget/working） | TS `ExtensionUIContext` 有 notify/setStatus/setWidget/setTitle/select/confirm/input/editor/setEditorText/getEditorText/pasteToEditor/setWorkingMessage/setWorkingVisible/setWorkingIndicator/setHiddenThinkingLabel/setFooter/setHeader/custom/onTerminalInput/addAutocompleteProvider/setEditorComponent/getEditorComponent/主题系列，interactive 渲染在 TUI 上，RPC 走 `extension_ui_request` 协议 | **已实现（2026-10-26）**：`notify`/`set_status`（→system 消息）、`confirm`（Dialog 弹窗）、`select`（选择列表）、`input`/`editor`（多行编辑器 dock：Enter 提交、Shift+Enter 换行、Esc/Ctrl+C 取消）、`set_editor_text`、`get_editor_text`（TUI 返回编辑器实时内容；RPC/ACP 返回空串，同 TS）、`set_title`、`set_widget`（dock 里编辑器上方/下方的内联行，`placement: aboveEditor\|belowEditor`，`lines: None` 移除）、`set_working_message`（spinner 文案）、`set_working_visible`。RPC 侧 confirm/select/input/editor 都发 `extension_ui_request` 并等响应，`opts.timeout` 生效；ACP 无回复通道 → 默认值 | 仍缺（TUI 组件层未复刻，需要组件树/渲染钩子）：`custom`（自定义组件）、`set_footer`/`set_header`（footer/header 工厂）、`on_terminal_input`（原始输入订阅）、`add_autocomplete_provider` / `set_editor_component` / `get_editor_component`（组件组合）、`set_hidden_thinking_label`/`set_working_indicator`（组件内部状态）、`paste_to_editor`（等价 setEditorText，未单列）、主题查询/切换方法 | 已确认保留（仅上述组件级方法） |
| 工具执行审批门（tool approval gate，interactive 模式） | TS 原版无此功能：`beforeToolCall` 仅用于扩展 dispatch，工具调用直接执行 | **2026-08-23 新增后已移除**：曾实现 `[a] Approve [d] Deny` 审批门 + YOLO 模式（Ctrl+Y / `/yolo`）；**2026-08-24 用户决定禁用**——approval_hook 不再安装、`ToolApproval`/`yolo_mode`/`SetYolo`/`ToolApprove`/`ToolDeny`/`ToolApprovalPending` 及相关 UI（徽章、yolo footer badge、a/d 键、Ctrl+Y、`/yolo` 命令）全部删除，工具调用直接执行，行为回到 TS 原版 | 用户决定禁用（对齐 TS 原版） | 已移除 |
| 块折叠 + scrollback 布局（pi-tui） | TS 原版 TUI 无折叠概念：消息/工具输出平铺，无 Ctrl+F 折叠交互 | **2026-08-23 新增后已移除**：曾实现 grok 式块折叠（`pi-tui/src/scrollback/`、`DisplayMode` 三态、"N tool calls" 聚合、"N more" 截断、Ctrl+F、滚动百分比）；**2026-08-24 用户决定删除并复刻 TS 原版**——`scrollback/` 模块整体删除，工具块始终完整渲染（完成工具不再折叠成一行），输出默认预览 10 行 + `... (N more lines, ctrl+o to expand)`（TS `FALLBACK_PREVIEW_LINES`=10 语义），Ctrl+O 展开全部，消息永不截断（转录滚动查看），滚动百分比指示删除 | 用户决定删除（复刻 TS 原版） | 已移除 |
| TUI 渲染层（对应原 `packages/coding-agent` 内 TUI 组件，即 `pi-tui`） | 原版 TUI 组件的具体渲染实现 | **2026-08-23 起已纳入范围（最小可用版）**：恢复历史 Elm 架构 pi-tui（ratatui 0.29），markdown 渲染整体改用 vendored grok-build `xai-grok-markdown`（见 THIRD-PARTY-NOTICES.md），不按原版自研。**2026-08-23 第三轮（样式对齐）**：主视图布局与配色已按 TS 原版 interactive 模式复刻——dark.json 调色板（accent `#8abeb7`、text `#d4d4d4`、userMessageBg `#343541`、toolPending/Success/ErrorBg `#282832/#283228/#3c2828` 等）、用户消息全宽背景盒、工具调用状态色盒（粗体标题+灰色输出）、移除顶栏，改为 TS 式底部 dock（spinner 状态行 + `─` 边框编辑器 + 两行 footer：dim cwd(branch) + 着色 context% + 右对齐模型名）。**2026-08-23 第六轮（像素级复刻，复用 vendor）**：① 启动 header（TS `builtInHeader` ExpandableText）——logo `Pi v1.83.1`（accent 粗体 + dim）+ 紧凑/展开两态快捷键提示（`escape interrupt · ctrl+c clear · / commands · ! bash · ctrl+o more`，展开列出全部 18 条），Ctrl+O（`app.tools.expand`）切换并同时展开全部工具输出；② footer 两行完整对齐 TS `FooterComponent`——line 1 `pwd (branch) • sessionName`，line 2 `↑in ↓out Rcache Wcache CH% $cost ctx%/window (auto)`（context 阈值着色 error>90/warning>70，`?/window` 未知态）+ 右对齐 `(provider) model • thinking`（reasoning 模型显示 thinking level）；③ 工具调用渲染 TS fallback 格式（粗体标题 + 空行 + `JSON.stringify(args, null, 2)` 默认色 + 输出）；④ assistant thinking 块（`thinkingText` 斜体）+ 终止原因提示（length/aborted/error 三态，error 色，对齐 TS `AssistantMessageComponent`）；⑤ 转录内容适配 TS ScrollView 锚定语义（内容不足一屏时顶对齐，溢出时跟随底部）；⑥ 状态栏/编辑器/对话框保持前几轮形态。工具输出预览 10 行 + `... (N more lines, ctrl+o to expand)` 提示（TS fallback 语义），Ctrl+O 展开。**2026-08-24 第七轮（工具块像素对齐）**：bash 工具走 TS 专用 renderer（`core/tools/bash.ts`）——`$ {command}` 粗体标题 + muted ` (timeout Ns)` 后缀、输出未展开时预览**尾部 5 视觉行** + 前导 `... (N earlier lines, ctrl+o to expand)`（`BASH_PREVIEW_LINES`=5）、muted `Elapsed {x.x}s`（运行中，tick 驱动每秒刷新）/ `Took {x.x}s`（完成，`formatDuration` 同款 `(ms/1000).toFixed(1)`）；其他工具保持 fallback（10 行尾部提示、无计时器）；**输出统一 toolOutput 色**——移除此前 Rust 增强的 diff +/- 着色（TS renderer 无此行为）。**2026-08-24 第八轮（主屏幕模式 + 工具块位置 + renderer 差距）**：①**主屏幕差分渲染**（对齐 TS `TuiMainScreen`）——移除 alternate screen，整个 UI 渲染进终端主屏幕（差分输出 + resize 清屏重放）；**2026-08-24 用户决定回退①**：主屏幕模式因退出清理缺失与 resize 尺寸错误问题回退为 alt screen（`EnterAlternateScreen`/`LeaveAlternateScreen`，每帧渲染进 ratatui buffer 后交 `line_screen` 行级差分重写；详见 PORTING_MISTAKES.md #118）。**代价（用户已知情）**：TS v0.87.1 默认 `tuiMode: "regular"` = `TuiMainScreen`，退出后转录留在终端 scrollback、可用终端自身查找；pi-rs 用 alt screen，退出即丢转录，也没有 TS alt screen 的搜索/跳转能力，②③④保留；②**工具块位置**：tools 与 messages 按共享 block-id 时间序穿插（TS chatContainer 顺序——工具块紧跟请求它的 assistant 消息之后，不再全部堆在消息上方）；③**read/grep/edit 紧凑 renderCall**：read `read {path}{:range}`（accent path + warning 范围，未展开只显示标题——TS `formatReadResult` 空串；展开态 2026-10-26 起显示**全部**行）、grep `grep /{pattern}/ in {path} ({glob}) limit {n}` + 15 行预览、edit `edit {path}` + diff 文本（TS 的 diff widget 渲染未复刻，见差距；read 结果的按语言语法高亮也未做——TS 走 `getLanguageFromPath` + `highlightCode`，pi-rs 只按 `toolOutput` 单色输出）；④**bash/read 截断警告**：`[Full output: path. Truncated: showing N of M lines]` warning 色（从结果 `details.truncation` 提取）。**2026-09-05 第十轮（消息排队对齐，TS interactive-mode handleSubmit/handleFollowUp/handleDequeue/queueCompactionMessage/flushCompactionQueue）**：①**Alt+Enter 排 follow-up**（TS `app.message.followUp`）——streaming 时按键时刻入队（镜像推入 + `Agent.steer/follow_up` 绕过 session 锁：命令任务整个 run 期间持锁，经通道会排到 run 结束后使 is_streaming 判定与 pending 显示失效；按键到 effect 执行之间 run 已结束时由 `RunSettledContinuations` 触发消费），压缩中入 TUI 层 compaction 队列（TS `queueCompactionMessage`），空闲等同 Enter（完整命令路由，TS `editor.onSubmit`）；Shift+Enter 仍为换行（TS `tui.input.newLine`）；②**Alt+Up 取回排队消息**（TS `app.message.dequeue` → `restoreQueuedMessagesToEditor`）——按 `getAllQueuedMessages` 顺序（session steering + compaction steer，然后 session follow-up + compaction follow-up）合并进编辑器，`\n\n` 连接，状态行 `Restored N queued message(s) to editor` / `No queued messages to restore`；③**pending 显示区**（TS `pendingMessagesContainer`）——dock 顶部新增排队区：dim `Steering: …`/`Follow-up: …` 行（`TruncatedText` 单行截断）+ `↳ alt+up to edit all queued messages` 提示，会话层由 `QueueUpdate` 事件（TS `queue_update` → `updatePendingMessagesDisplay`）驱动，入队时 UI 本地即时更新；④**压缩期间排队 + flush**（TS `compactionQueuedMessages`/`flushCompactionQueue`，对齐差距 #26）——Enter/Alt+Enter 压缩中入 compaction 队列（扩展命令仍立即执行），`compaction_end` 后 flush（扩展命令先立即执行、第一条非命令消息作新 prompt、其余按模式入 steer/followUp；失败清队列还原并提示，TS `restoreQueue`；aborted 时也 flush）；Esc 在压缩中 = `abortCompaction`（无锁 `CompactionAbortHandle`，压缩运行在持锁任务里经通道中止会排在锁后）；status 区显示 TS `CompactionStatusIndicator` 同款标签（manual/overflow/auto + esc to cancel）；⑤**排队消息不进气泡**（TS `message_start` role==user 语义）——提交路径不再直接画用户气泡，bridge 转发 `MessageStart(User)` → 聊天区（排队中的消息只在 pending 区显示，被消费后才进转录；Esc 中断还原后不再残留未发送的气泡）；⑥**run 级 spinner**——新增 `AgentStart/AgentEnd` 事件映射（TS `isStreaming = _isAgentRunActive`）：同一 run 的多条消息与工具执行间保持 spinner，排队消息消费触发的续跑也能驱动 spinner（此前 MessageEnd 每条复位）；`prompt()` 补 TS 同款手动压缩中抛错（"Cannot submit a prompt while compaction is in progress"，TUI 在自己层排队不受影响，RPC/编程调用方报错）。**2026-09-05 第十一轮（/compact + provider 重试显示）**：①**`/compact [instructions]`**（TS `handleCompactCommand` → `session.compact()`）——先无锁 abort 在飞 run（TS compact() 同款 `_disconnectFromAgent` + `abort()`）再由任务执行；错误/结果经 `CompactionEnd` 事件回显（TS 忽略返回值），补全列表 + `/help` 同步；manual 压缩补齐 TS 接线：`compact()` 注册 `compaction_abort`（`is_compacting()`/`abort_compaction()`/`prompt()` 压缩中抛错此前对 manual 全失效）+ 完结时发 `CompactionEnd`（先清 abort 再 emit，对齐 TS #3852cb2b8 顺序，aborted → "Compaction cancelled"）；②**重试显示**（TS `RetryStatusIndicator` + `CountdownTimer`）——`auto_retry_start`/`summarization_retry_scheduled` → status 区 warning 色 spinner + 逐秒递减 `Retrying (n/m) in Xs... (esc to cancel)`（Tick 驱动，`started_at` 实时计算剩余秒）；`auto_retry_end` → 清除，仅最终失败时报 `Retry failed after N attempts: {finalError}`；`summarization_retry_scheduled` 先 showError 再倒计时；`summarization_retry_attempt_start/finished` 清倒计时回落压缩标签（branchSummary 源 Rust 未实现分支摘要，不适用）；Esc 在自动重试退避中 = `abortRetry`（无锁 `RetryAbortHandle`，退避在持锁任务里；TS auto_retry_start 替换 onEscape），压缩重试倒计时期间 Esc 仍走 abortCompaction（TS 不替换 onEscape）。新增 E2E：重试倒计时 + Esc 中止（"Retry cancelled"）+ 后续消息正常跑；/compact 事件回显（小会话 "Nothing to compact (session too small)"）。 | 用户决定：先恢复最小可用，再逐模块对齐原版 | 已确认保留 |

| App-owned 文本选择：组件级鼠标分发（`pi-tui` app.rs `handle_mouse`） | TS `TuiAltScreen.handleMouseEvent` 先把鼠标事件分发给布局组件（`MouseRegion`、textarea、OSC 8 超链接激活、右键粘贴）；只有无人处理时才走全屏选择 | 仅实现全屏选择本身：press/drag/release → 选择；不做组件级鼠标分发、不激活 OSC 8 超链接、无右键粘贴、不点选编辑器光标 | 原版这些能力依赖组件级 `handleMouse` 基础设施，pi-rs 组件层尚未移植；全屏选择是用户本轮明确要求的核心 | 已确认保留 |
| App-owned 文本选择：复制反馈（`pi-coding-agent` interactive.rs `AgentCmd::CopySelection`） | TS `flash("Copied!")` 在 alt screen 顶部叠加瞬时提示；失败时 `flash(error, 5000)` | 成功后写入 system 消息 `Copied!`，失败写 `Failed to copy to clipboard: {e}`（与 Ctrl+X/`/copy` 同款，沿用本 port 无 flash 层的既定做法） | pi-tui 无 flash 叠加层；system 消息是既有的复制反馈通道 | 已确认保留 |
| App-owned 文本选择：CJK 分词（`pi-tui` selection.rs `word_range`） | `Intl.Segmenter`（word 粒度）对 CJK 用词典分词，双击 `中文` 选中整个词 | Rust 用 UAX #29 `split_word_bounds`（无 CJK 词典），双击选中单个表意字 | 复刻 ICU 词典分词超出范围；字符级选择与 grapheme 吸附仍正确 | 已确认保留 |
| App-owned 文本选择：自动滚动节奏（`pi-tui` app.rs `selection_auto_scroll`） | `setInterval(..., 50)` 每 50ms 滚动一行 | 由 interactive 主循环 tick 驱动（100ms/行） | pi-tui 无独立定时器；tick 驱动与现有 spinner/重试倒计时一致 | 已确认保留 |
| App-owned 文本选择：内容快照上限（`pi-tui` app.rs `MAX_SELECTION_CONTENT_ROWS`） | 每帧物化整份文档（`scrollContentLines`），无上限 | 仅在按下时物化一次，>20_000 行时内容空间选择不可用（屏幕空间选择仍可用） | 避免超长会话 OOM；正常长度会话无差异 | 已确认保留 |

## 对"已确认保留"条目的额外约束

### 扩展系统

**允许偏离的范围：内部实现。不允许偏离的范围：对外 interface 和函数
行为。** 具体来说：

- 扩展系统暴露给上层（`pi-coding-agent` 其他模块、以及未来 `pi-tui`
  如果要接入）的公开函数签名、参数、返回类型、错误类型、事件
  variant，必须和原 TS 版本在语义上一致——即阶段一分析文档里"对外
  接口"那一节列出的东西，不能因为内部实现变了就跟着变
- 阶段三的"契约级：接口行为对齐"对扩展系统模块**仍然适用，不能因为
  这条已经登记在 DEVIATIONS.md 就跳过**。DEVIATIONS.md 里免检的是
  "内部怎么实现"，不是"对外行为对不对"。换句话说，行为对照表里
  "是否一致"这一列，扩展系统模块依然要填真实结果，不能因为有这条
  登记就默认填"是"
- 如果后续发现内部实现方式的改变导致对外行为出现了不该有的偏差
  （比如错误类型变了、事件触发时机变了），这属于新的、未登记的偏差，
  走 CLAUDE.md 4.2 节的"未记录偏差"流程处理，不能套用这条已确认的
  登记

### TUI

- **2026-08-23 更新**：TUI 已以最小可用形态纳入范围（`pi-cli -i` →
  interactive 模式 → pi-tui Elm 架构；markdown 渲染依赖 vendored
  `xai-grok-markdown`，见 THIRD-PARTY-NOTICES.md）。本条偏差的含义收窄为：
  **组件层不按原版 TS 逐行复刻**（Ratatui + grok 管线替代原版自研组件库）。
- **2026-08-23 第三轮更新（样式对齐）**：主视图（transcript + dock）的布局
  与配色已与 TS 原版对齐（见上方表格条目）：顶栏移除，模型名/上下文占用量
  移入底部两行 footer；输入框改为边框式编辑器（borderMuted `─`）；用户消息
  全宽 `userMessageBg` 色块、工具调用按 pending/success/error 三态色块、
  assistant 纯文本——与 TS interactive 模式一致。工具输出预览 10 行 + `... (N more lines, ctrl+o to expand)` 提示（TS fallback 语义），Ctrl+O 展开。
- **2026-08-23 第四轮（bug 审查修复）**：工具状态链与 slash 命令审查修复（详见
  PORTING_MISTAKES.md #112）：工具事件全链按 `tool_call_id` 键（同名工具不再
  互相污染）、工具输出改为快照替换语义（修复输出从不显示/重复叠加）、bash 流式
  输出可见；slash 菜单填充内建+扩展命令（`/` 弹出、Enter 选中即执行，对齐 TS
  下拉行为）、`/model` 结果回传反馈（成功更新 footer/失败报错）、`/new` 清转录、
  Shift+Enter 换行。
- **2026-08-23 第五轮（slash 菜单样式对齐）**：slash 命令菜单改为 TS 原版
  SelectList 样式——内联渲染在编辑器内部（无边框/标题/背景），`→ ` accent
  前缀 + accent 选中文本、muted 描述对齐第二列（主列宽上限 32）、最多 5 行、
  滚动 `(n/m)` 提示、无匹配 `No matching commands`；Tab 应用补全、Right 不再
  选中（详见 PORTING_MISTAKES.md #113）。
- **2026-08-25 第六轮（补全对齐）**：Tab 改为**应用选中项**（与 TS
  `tui.input.tab` 一致、Down 才是下一个）、Enter 对 `/` 补全应用后提交 / 对
  `@` 补全应用后不提交、Tab 无弹窗时触发补全（不再插 4 个空格）、应用时替换
  整段前缀（对齐 TS `applyCompletion`）。
- **2026-08-25 第七轮（补全功能补齐）**：
  ① `@` 文件补全——`pi-tui/src/completion.rs` 用 `ignore` 遍历（gitignore/
  hidden/follow/排除 `.git`，对齐 TS 的 fd 语义）+ `scoreEntry` 打分 + 目录优先
  + 引号/`~`/`./`/绝对路径 + 目录不加空格可继续补全；② 命令参数补全——
  `/model` 用可用模型快照 fuzzy 过滤（对齐 TS `getModelSearchText`），扩展命令
  走其 `get_argument_completions`（pi-extension-api 原有回调，此处接线）；
  `/login` 参数补全未做（API-key 版 `/login`/`/logout` 已实现，OAuth 仍为范围外）；③ fuzzy 匹配：
  移植 `fuzzy.ts`（子序列打分 + 数字字母换位回退），slash 命令与 `/model`
  参数共用；④ 触发上下文——行首 `/`、`@` 仅 token 边界（行首/空白后）触发、
  附件补全 20ms debounce（TS `ATTACHMENT_AUTOCOMPLETE_DEBOUNCE_MS`）、Tab
  强制路径补全；⑤ `autocompleteMaxVisible` 设置接线（session settings →
  completer `max_visible`，clamp 3..=20）。实现细节：slash 命令候选同步算出
  （TS 侧 fuzzy 同步、debounce 0，行为等价；同步消除 Enter 竞态）；`@`/参数
  结果异步回填 + `request_seq` 丢弃过期 + `has_fresh_results`（Enter/Tab 只
  应用与当前输入一致的结果）。详见 PORTING_MISTAKES.md #121/#122。
- **2026-11-15 交互选择器补齐**：`interactive/selectors.rs` 实现 Model / Thinking /
  Theme / Settings / Session 选择器（面板渲染复用 `AppMode::Panel`），并接通
  Ctrl+L（模型选择器，替换原清屏）、Ctrl+T（thinking 折叠 + 持久化）、
  Shift+Tab（循环思考级别）、Ctrl+Shift+P（反向循环模型）、thinking delta 流式
  输出。选择器为有界子集（Settings 14 项、Session 无重命名/删除、内置主题仅
  dark/light、模型选择器无后台目录刷新），详见 `crates/pi-coding-agent/DEVIATIONS.md #39`。
  tree/fork 选择器仍不在范围内（#20）。
- 已登记的简化：~~消息 wrap 是 `word_wrap_line_with_joiners` 的简化版~~
  **2026-08-23 第二轮已升级**：wrap 现为 grok 原版 joiner 实现（vendored
  `pi-tui/src/render/wrap.rs`，含表格行保护/blockquote 续行前缀/单调游标
  线性复杂度）；joiners 已缓存（`Markdown::joiners()`）供后续复制保真接线。
  仍简化的：多行编辑已换 grok textarea（12.7k 行 widget）；slash 命令中
  `/quit`/`/exit` 静默无效、`CycleModel`/`SetThinkingLevel` 等为 no-op
  stub——属最小可用简化。
- **主题（2026-10-09 初版，2026-10-26 校正）**：`Theme` 现覆盖基准
  v0.87.1 `dark.json`/`light.json` 的 **56 个颜色 token 中的 52 个**
  （逐 token 对齐），markdown 调色板与代码块语法色都读活动 `Theme`，
  `Msg::SetTheme` 重染已有块。**未移植的 4+3 个 token**：
  `scrollbarTrack`/`scrollbarThumb`/`searchMatchBg`/`searchMatchText`
  （alt screen 的滚动条与搜索高亮——pi-rs 无搜索/滚动条 UI），以及
  `toolDiffAdded`/`toolDiffRemoved`/`toolDiffContext`（TS 的 edit diff
  widget 着色，pi-rs 的 edit 块只渲染纯文本 diff，见「TUI 渲染层」③）。
  **有意偏差**：代码块
  语法着色的 TS 实现是 highlight.js（`buildCliHighlightTheme()` 把
  highlight.js 类别映射到 `syntax*` token），Rust 走 vendored grok 管线的
  syntect，`syntect_theme()` 用 TextMate scope 名近似同一套 `syntax*`
  token——两者分类体系不同，个别 scope 的归类可能与 highlight.js 不完全
  一致（但配色都来自同一组 `syntax*` token）。内置主题列表/交互主题选择器
  已补齐（2026-11-15，dark/light）；**仍未移植**：自定义主题 JSON 加载、
  文件热重载、自动明暗主题子菜单、HTML 导出主题色（见 DEVIATIONS 其它条目）。
- 一旦后续对齐检查覆盖 TUI 组件，需要单独走阶段一到阶段三；本条记录
  届时更新或移除，不要留着过期的“已确认保留”误导后续判断。
| `reload()` / `_buildRuntime()` | TS `reload()` 调用 `_buildRuntime()` 重建整个 ExtensionRunner（重新从磁盘加载扩展文件、重建工具注册表、重新绑定所有回调） | Rust `reload()` 只调用 `settings_manager.reload()`，不重建 ExtensionRegistry | Rust 扩展通过 `Arc<ExtensionRegistry>` 在构造时一次性注册，运行时不支持热重载。TS 扩展是文件驱动的动态加载（`.ts`/`.js` 文件 → ResourceLoader → ExtensionRunner），Rust 扩展是程序化注册的静态引用（`registry.register()` → `Arc<ExtensionRegistry>`），没有"运行时重建"的概念 | 已确认保留 |
| `bind_extensions()` | TS `bindExtensions()` 设置 `_extensionUIContext`、`_extensionMode`、`_extensionCommandContextActions`、`_extensionAbortHandler`、`_extensionShutdownHandler`、`_extensionErrorListener`，然后调用 `_applyExtensionBindings()` 和 emit `session_start` | Rust `bind_extensions()` 接受 `ExtensionBindings` 结构体，存储相关字段但不执行动态绑定 | Rust 扩展通过 `ExtensionContext` 和 `EventPublisher` 直接通信，没有 TS 的 ExtensionRunner 回调注册机制。`_applyExtensionBindings()` 的等价逻辑在构造时通过 `ExtensionContext::new()` 完成 | 已确认保留 |
| `create_replaced_session_context()` | TS 从 `_extensionRunner.createCommandContext()` 创建 `ReplacedSessionContext`，附加 `sendMessage`/`sendUserMessage` 方法 | Rust 返回一个简化的 `ReplacedSessionContext` 结构体，包含 `send_message`/`send_user_message` 闭包 | Rust 没有 ExtensionRunner 的 `createCommandContext()` 方法。等价功能通过 `ExtensionContext` 直接暴露给扩展 | 已确认保留 |
| `ExtensionEvent` / `ExtensionAPI` → `HookHandler` / `HookRunner` | TS 使用 `ExtensionEvent` enum + `ExtensionAPI` trait 的事件分发机制，通过 `event_from_agent_event()` 转换层将 `AgentEvent` 映射为扩展事件 | Rust 使用 `HookHandler` trait（所有方法有默认空实现）+ `HookRunner`（按 priority 排序分发），void hooks 并行 fire-and-forget，modifying hooks 顺序执行可 Cancel。参考 ZeroClaw 的 Hook 系统设计 | 消除 `ExtensionEvent` enum 的转换层开销，简化扩展实现（只需实现关心的方法）。事件语义等价：`on_session_start` ≈ `session_start` event，`before_tool_call` ≈ `tool_call` event 等 | 已确认保留 |
| `export_html()` 主题支持 | TS 使用 `settingsManager.getTheme()` + `createToolHtmlRenderer()` + `exportSessionToHtml()` 生成带主题和工具渲染的 HTML | Rust 使用内联 CSS 生成简化版 HTML，不支持主题切换和工具自定义渲染 | 主题系统和工具 HTML 渲染器是 TUI 层功能，不在 pi-coding-agent 当前范围内。基础 HTML 导出功能已实现 | 已确认保留 |

## JS/TS 扩展文件加载（2026-10-26 更正）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `core/extensions/mod.rs:load_extension_now` / 扩展发现 | TS `ResourceLoader` 从磁盘加载 `.ts`/`.js` 扩展文件进 V8（Bun）运行时，`pi install` 后立即可用；示例目录 68 个扩展全部可加载 | **main 分支没有 JS 运行时**：`load_extension_now` 恒返回 `Err("JS extension loading requires a JS extension runtime (see feat/bun-extension-compat branch)")`，`extension_paths` 里的 `.ts`/`.js` 文件不会被加载（只有 Rust 内置扩展 `subagent`/`web_search` 与程序化注册的扩展工作）。此前本文件登记的 `js_shims.rs`/`js_runtime.rs`（typebox / `@earendil-works/pi-tui` / Node built-ins shim、"63/68 可加载"）属于 `feat/bun-extension-compat` 分支的实现，**main 分支上不存在这些文件**，已随本条更正删除 | JS 运行时（V8 + shim 层）未进入 main；发布版只带 Rust 扩展 | 已确认保留（**能力缺失已如实登记**；需要 JS 扩展时改用该 feature 分支） |

## 剪贴板（2026-08-25，pi-tui `src/clipboard.rs` + app.rs 快捷键 + interactive `/copy`/Ctrl+X）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | -------------- | -------- | -------- |
| 剪贴板写通道顺序（`copy_to_clipboard`） | ① 原生 addon（非 Linux）→ ② 平台工具（termux-clipboard-set/wl-copy/xclip/xsel，xclip/xsel 仅在 `DISPLAY` 存在时）→ WSL 无 WSLg 时 WT_SESSION 发 OSC 52 否则 PowerShell 写 Windows 剪贴板 → ③ OSC 52 兜底（远程会话或无显示会话；>100k 编码字符丢弃并报错） | **已按原版对齐**（2026-10-12）：平台工具 gating 与 TS 一致（xclip/xsel 仅 `DISPLAY`）、WSL 分支（WT_SESSION → OSC 52，否则 `wslpath`+PowerShell Set-Clipboard）、osc52 触发条件（remote / headless）、超限报错与平台提示 | 无原生 addon，非 Linux 用 `pbcopy`/`clip` 等价；其余分支已逐条复刻 TS #9688/#9618 | 已对齐 |
| 剪贴板读（`read_clipboard_text`） | macOS/Windows 用原生 addon `getText()`；Linux 上 Wayland 用 `wl-paste --no-newline --type text`，其余走原生 addon（clipboard-rs，X11）；全部静默失败返回 null | macOS `pbpaste`、Windows `powershell Get-Clipboard -Raw`、Linux Wayland `wl-paste` 否则 `xclip`/`xsel`；失败静默返回 None。**仍存差异**：① 无 `termux-clipboard-get`（termux 上读剪贴板不可用）；② Linux 非 Wayland 下 `xclip`/`xsel` 未按 `DISPLAY` 门控（TS 走原生 addon，无显示时静默失败；pi-rs 会尝试 spawn 并同样静默失败，行为等价但多一次进程） | 无原生 addon；平台工具覆盖等价场景 | 已确认保留（termux 读、`DISPLAY` 门控为已知残差） |
| 渲染策略：行级差分渲染（interactive.rs 主循环 / app.rs `run()`，`pi-tui/src/line_screen.rs`） | TS `TuiAltScreen.doRender` / `TuiMainScreen.doRender`（grok-build）：整行比较、整行重写（`ESC[{row};1H` + `ESC[2K` + 整行），首帧/尺寸变化时全量清屏重绘（`ESC[2J`），更新批次用 synchronized output（`ESC[?2026h/l`）包裹 | **2026-08-25 起同款行级差分**：`view()` 渲染进 ratatui buffer → `buffer_to_lines` 序列化为 ANSI 行 → 与上一帧逐行比较，只重写变化的行；首帧/尺寸变化全量重绘；synchronized output 包裹。**2026-08-25 曾短暂用每帧 `Terminal::clear()` + 全量重绘（已废弃）** | 行级整行重写不存在 cell 级局部更新，宽字符（CJK）不会被半个覆盖——终端上不会留下"每帧固定在原位"的陈旧字符（ratatui cell 级 diff 在 tmux / Windows Terminal 等终端上有此残留问题）。与 TS 原版（grok-build）策略一致；PTY e2e 用 ANSI 模拟器验证滚动不变量（↑↓ 往返、gg/G、流式、resize） | 已确认保留 |

## 退出快捷键：移除 app 级 Ctrl+D（2026-09-28，用户决定）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `pi-coding-agent/src/modes/interactive.rs:handle_key`、`pi-tui/src/app.rs:handle_key`、`pi-tui/src/keymap.rs` `Action::Quit`、启动 header 提示 | `app.exit` 默认绑定 ctrl+d（`core/keybindings.ts:95`）：`CustomEditor.handleInput`（`components/custom-editor.ts:117`）在编辑器为空时触发 `handleCtrlD` → `shutdown()` 退出；编辑器非空时不拦截，落到编辑器 `deleteCharForward`（textarea 默认绑定 ctrl+d） | **app 级拦截彻底移除**：Ctrl+D 不再退出，无论编辑器空否都落到编辑器 readline 键位 `delete-char-forward`（空输入 no-op）。`Action::Quit` 默认键位仅保留 Esc；启动 header 紧凑态改为 `escape interrupt · ctrl+c clear · / commands · ! bash · ctrl+o more`，展开态删除 `ctrl+d to exit (empty)`（19→18 条）。退出路径只剩双击 Ctrl+C 与 `/quit`。E2E 测试统一改用 `Tui::quit()`（双击 Ctrl+C）；单测新增 `ctrl_d_does_not_quit_and_deletes_forward` 回归防护 | 用户明确要求"彻底移除 app 级别拦截"（见对话） | 已确认保留 |

## Ctrl+C 语义（2026-10-26，pi-coding-agent `modes/interactive.rs:handle_key`）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `modes/interactive.rs:handle_key`（Ctrl+C 分支，对齐 TS `handleCtrlC`） | `app.clear` 绑 ctrl+c → `handleCtrlC()`：500ms 内连按两次 `shutdown()`，否则 `clearEditor()`。**流式中不会中断**（中断只走 Esc / `app.interrupt`） | 连按两次 → 退出（同 TS）；单次 → **清空编辑器 + 关闭补全菜单**（2026-10-26 修复：此前空闲时单次 Ctrl+C 什么都不做，而启动 header 却写着 `ctrl+c clear`）；**额外**：若有 run 在飞，同时 `Effect::Abort` 中止（e2e `tui_ctrl_c_aborts_long_stream` 钉住） | pi-rs 保留"单次 Ctrl+C 也能中止"作为安全网（TS 用户按 Esc）；这是有意的超集，不是遗漏 | 已确认保留（abort 超集） |

## 配置目录与项目信任（2026-10-09，用户确认）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | -------------- | -------- | -------- |
| `config.rs:CONFIG_DIR_NAME`（`get_pi_rs_home` / `get_agent_dir`） | 配置目录名来自 `package.json` 的 `piConfig.configDir`（默认 `.pi`，`CONFIG_DIR_NAME`）：用户级 `~/.pi/agent/`，项目级 `{cwd}/.pi/` | 硬编码 `CONFIG_DIR_NAME = ".pi-rs"`：用户级 `~/.pi-rs/agent/`（`PI_RS_HOME` 可覆盖），项目级 `{cwd}/.pi-rs/` | 2026-10-09 用户确认：pi-rs 作为独立工具，有意使用自己的配置目录名，避免与真实 pi 的 `.pi` 冲突 | 已确认保留 |
| 项目信任门控（`core/trust_manager.rs`、`core/project_trust.rs`、`core/settings_manager.rs`、`core/resource_loader.rs`、`crates/pi-cli/src/run.rs`） | TS 对 `{cwd}/.pi/{settings.json,extensions,skills,prompts,themes,SYSTEM.md,APPEND_SYSTEM.md}`（v1.0.0 另含 `mcp.json`）做项目信任门控：interactive 弹 "Trust project folder?"；`ResourceLoader`/`SettingsManager` 按 `isProjectTrusted()` 决定是否加载项目资源，未受信任时项目资源全部忽略；未配置 `defaultProjectTrust` 时 TS 默认 `ask` | **资源门控不做**：`.pi-rs/` 下项目资源无条件加载，无信任提示；`ResourceLoaderOptions` 无信任字段；`SettingsManager.project_trusted` 恒为 `true`。**但 `ctx.isProjectTrusted()` 是真算的**：按 TS `resolve_project_trusted` 顺序解析——`--trust`/`--no-trust` → 项目是否含需信任资源 → 扩展决策 → 已存决策（与 settings 使用同一个 `{agent_dir}/trust.json`）→ `defaultTrust`。**pi-rs 默认策略是 `always`（有意偏离 TS 的 `ask`）**；只有 `settings.json` 的 `defaultProjectTrust` 设为 `ask`/`never`，或使用 `--default-trust`，才收紧。`--default-trust ask\|always\|never` 在 print/json/interactive/RPC/ACP 全部透传；非法/缺值在启动前硬失败，不再静默变成 `ask` 或吞掉后续 flag。`hasUI` 取 `ui_context.is_some()`（RPC/ACP 也为 true）。print/json 路径不再因未信任而退出 | 2026-10-09 用户确认：信任门控不做，全部为可信任；2026-10-28 用户确认：默认信任策略使用 `always`，由 settings 覆盖。`ctx.isProjectTrusted` 保留 TS 语义供扩展（subagent 确认门）使用 | 已确认保留（门控不做 + 默认 always）+ `--trust`/`--default-trust`/`hasUI` 已接线（2026-10-26 / 2026-10-28） |

## footer 扩展状态行 + 未知上下文显示（2026-10-12，pi-tui `render_footer`）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `crates/pi-tui/src/app.rs:render_footer`（footer 第三行） | `FooterComponent.render` 末尾输出扩展状态行（`footerData.getExtensionStatuses()` 按 key 排序 + `sanitizeStatusText`，dim 风格截断） | 无第三行；扩展 `set_status` 经 TUI 桥接转 system 消息展示 | pi-tui 尚无 `ReadonlyFooterDataProvider` 等价物（git branch 由 `current_git_branch` 直接算、无扩展状态订阅机制）；扩展 UI 桥接已有既定的 `set_status`→system 消息通道，再加 footer 行会重复展示 | 已确认保留 |
| `crates/pi-coding-agent/src/core/agent_session.rs:get_context_usage` + `pi-tui/src/app.rs:render_footer` | `getContextUsage()` 对"无 model / contextWindow<=0"返回 `undefined`（footer 显示 `0.0%/0`），对"压缩后用量未知"返回 `{percent:null}`（footer 显示 `?/window`）——两种未知态可区分 | Rust `get_context_usage()` 两种情况都返回 `None`，footer 统一显示 `?/window` | pi-rs `ContextUsage` 不携带 Option 化的 percent，区分两种未知态需改动 session API；退化场景（model 无 contextWindow）在 interactive 中不会出现，post-compaction `?` 语义已对齐 | 已确认保留 |

## 扩展边界事件（2026-10-12，hook runner 边界分发）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `pi-extension-api/src/hook.rs`（turn_end 通知 hook） | TS 466db0fec 把 `turn_end` 从 void 事件改为 `emitBoundary` 边界（handler 可返回 entries/continue），同一事件不再以 void 形式分发 | pi-rs 新增 `on_turn_end_boundary`/`on_agent_before_settle_boundary` 边界（`HookRunner::run_boundary`，顺序、可返回结果），**同时保留** void `on_turn_end` 作为 pi-rs 内部通知通道 | Rust 扩展为程序化注册，已有内置扩展可能依赖 void `on_turn_end` 通知；边界与通知职责分离更清晰 | 已确认保留 |
| `pi-extension-api` 边界参与标志 | TS 由 `hasHandlers(type)` 从注册表推导 handler 是否处理某事件 | Rust 需 handler 显式覆写 `participates_in_boundary(kind)`（无法反射检测方法覆写）；未覆写则不参与，caller 可整段跳过预览构建 | 避免无参与者时也做 O(n) 的 session 预览克隆 | 已确认保留 |

## P1-7 TranscriptContext 已完成项与保留差异

TS `9e05370b2` 的 transcript system/tool 变更已在当前 `.version` 基准内完成：

- `system-prompt` sections 化；
- provider native mid-conversation system/tool change 发送；
- `AgentContext.systemPrompt` 仍作为兼容输入源保留。

具体实现阶段见 [`MILESTONE.md`](MILESTONE.md) 的 P1-7 条目；兼容输入源等有意差异见各 crate 的 `DEVIATIONS.md`。

## `user_bash` operations（2026-10-12，pi-coding-agent）

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| `interactive.rs`/`agent_session.rs:interpret_user_bash_result` | `UserBashEventResult` 可为 `{ operations: BashOperations }`（自定义 exec 路由）或 `{ result }`；两者恰好一个 | Rust 接受 `{ result }`；`{ operations }` 一律返回 `Err`（fail-closed，不回落本地执行） | Rust 扩展为程序化注册，`operations` 是一个含 `exec` 函数的 JS 对象，无法用 `serde_json::Value` 表示；保留 fail-closed 语义避免静默回落本地 | 已确认保留 |

## 宿主向 PI-RS 能力（2026-12-27，下游宿主需求）

TS 原版没有以下能力，均为**纯增量**（不改变既有 API/事件字段语义）：

| 位置（文件:行/函数名） | 原 TS 行为 | Rust 实际行为 | 修改原因 | 确认状态 |
| ---------------------- | ---------- | ------------- | -------- | -------- |
| 队列项单条撤回（`agent_session.rs:withdraw_steering/withdraw_follow_up/withdraw_queued`、`PendingQueueItem`、`QueueUpdate` 新增 `steeringItems`/`followUpItems`；核心侧见 `pi-agent-core/DEVIATIONS.md` #8） | 队列只有 `getSteeringMessages()`/`getFollowUpMessages()` 文本数组 + `clearAllQueues()` 整队清空，`queue_update` 事件不带 id | 队列项带稳定 id（`steer-N`/`follow-up-N`）；按 id 撤回单条并返回被撤回项；`queue_update` 追加带 id 的项数组；`clear_all_queue_items()` 给出带 id 的清空结果 | 下游宿主（Durable GUI）需要排队 chips 的"× 撤回"以及 Stop 后把被撤回输入回填草稿 | 已确认保留 |
| 上下文 reset / handoff（`agent_session.rs:reset_context`、`session_manager.rs:SessionEntry::ContextReset`/`append_context_reset`、`AgentSessionEvent::ContextReset`；核心侧见 `pi-agent-core/DEVIATIONS.md` #9） | 只有 `/compact`（摘要后继续）与 `navigateTree`（会话树内移动），没有"带交接说明开新上下文"的原语 | `reset_context(note)` 追加 `context_reset` 会话条目（JSONL 耐久）并重建模型上下文：之前的内容全部出上下文，`note` 以 `[Context Handoff]\n…` 作为新上下文第一条用户消息；恢复会话按会话投影重建，所以重开也从同一新上下文开始；run/压缩进行中拒绝；待发送队列不动 | 下游宿主需要"新建上下文并交接"、长会话主动换上下文 | 已确认保留 |
| 崩溃续跑（`agent_session.rs:pending_run_state/repair_pending_tool_calls/resume_pending`、`session_manager.rs:open_exclusive/open_read_only/is_writable`） | 会话只是 JSONL 事件流，无 run/task 状态机与检查点，崩溃后无 `resume()` 语义，同一会话可被多个进程同时写 | `pending_run_state()` 从持久 transcript 推断悬空工具调用与"是否需要继续"（每个工具轮边界的消息本身已落盘，不需要额外检查点条目）；`repair_pending_tool_calls()` 给悬空调用补 `is_error` 工具结果（**不重跑**工具）；`resume_pending()` 修补后继续跑到 settled 并返回 `ResumeReport`；`open_exclusive()` 用 `<session>.lock` 的 `flock` 独占锁提供单写者语义，`open_read_only()` 不抢锁且永不落盘 | 下游宿主做 worker-per-session：崩溃后接着跑、且两个 worker 不会互相覆盖同一个会话 | 已确认保留 |

## 剩余已知差距（2026-10-26 收口清单）

以下是复核后**仍然存在**、且已登记的差距（不是 bug，是有意/未排期）；每条都能在这里找到
原因，不要在"对齐检查"里当新问题重复登记：

| 差距 | 位置 | 状态 |
| ---- | ---- | ---- |
| read 结果的语法高亮（TS `highlightCode` 按文件扩展名着色） | `pi-tui/src/app.rs:render_read_tool_block` | 未做；按 `toolOutput` 单色渲染，见「TUI 渲染层」③ |
| edit 的 diff widget（TS 逐行 +/-/context 着色） | 同上（`ToolRenderer::Edit`） | 未做；与 `toolDiff*` 三个主题 token 一起缺 |
| alt screen 的搜索高亮 / 滚动条 / 前后 prompt 跳转 | `pi-tui`（无对应实现） | 未做；`searchMatch*`/`scrollbar*` token 一并缺 |
| 剪贴板读：termux 与 `DISPLAY` 门控 | `pi-tui/src/clipboard.rs` | 已知残差，见「剪贴板」 |
| 扩展组件级 UI（`custom`/`set_footer`/`set_header`/`on_terminal_input`/补全 provider/编辑器组件/主题查询） | `pi-extension-api::ExtensionUIContext` | 未做（需要组件树），见表格「扩展 UI」 |
| `meta` / `radius` provider 目录条目 | `xtask/src/generate_models.rs` + 目录 | 未做；下次 `generate-models` 一并补（pi-ai DEVIATIONS #17） |
| anthropic OAuth 的 Claude Code 工具名归一化 | `providers/anthropic.rs`（`CLAUDE_CODE_TOOLS` 常量已在） | 暂缓（pi-ai DEVIATIONS #10） |
| PowerShell 工具、llama.cpp router、cache warming 展示面（`/session`）、远程目录自动刷新 | 见 pi-coding-agent DEVIATIONS #10/#27/#29/#30/#15 | 未实现（多数是用户明确排除或等使用场景） |
