# CONTRACT_ALIGNMENT.md — pi-tui

按 CLAUDE.md 阶段三的契约级对齐表记录 pi-tui 公开渲染行为与 TS 原版
（`packages/coding-agent/src/modes/interactive` + `packages/tui`）的对照。
"是否一致"列填"否"时必须引用 `DEVIATIONS.md` 对应条目。

## 主视图（transcript + dock）

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 启动 header | `builtInHeader` ExpandableText：logo `Pi v{version}`（accent 粗体 + dim）+ 紧凑提示行 + `Press ctrl+o to show full startup help...` + 空行 + onboarding；Ctrl+O 展开为 19 条完整快捷键列表 | `header_lines()` 渲染 logo + 紧凑提示（`escape interrupt · ctrl+c clear · / commands · ! bash · ctrl+o more`，无 ctrl+d）+ `Press ctrl+o ...`；Ctrl+O 展开为 18 条（已删 `ctrl+d to exit (empty)`）；onboarding 行已删除 | 是（有意偏差，见 DEVIATIONS.md） | 移除 ctrl+d 退出 + onboarding 删除（均见 DEVIATIONS.md） |
| 转录锚定 | ScrollView `follow: "end"`：内容不足一屏时 `scrollTop = 0`（顶对齐），溢出时跟随底部 | 内容不足一屏时顶对齐，溢出时跟随底部（alt screen 内裁剪，历史靠转录自身滚动） | 是 | |
| 渲染模式 | 默认 `tuiMode: "regular"`（TuiMainScreen，虚拟 buffer 差分渲染） | alt screen + ratatui 直接渲染；每帧 `Terminal::clear()` + 整帧重绘（不依赖 diff 保真度，见 DEVIATIONS.md 渲染策略条目；`view()` 内仍保留缓冲 Clear，TestBackend 单测不变） | 否 | 有意保留 alt screen + 全量重绘（见 DEVIATIONS.md） |
| 工具块位置 | chatContainer 按事件顺序追加：工具块紧跟请求它的 assistant 消息 | blocks 按共享 block-id 时间序排序穿插 | 是 | |
| 用户消息 | `UserMessageComponent`：全宽 `userMessageBg` 盒（padX=1, padY=1）+ markdown | `render_user_block`：全宽背景盒 + markdown 行 | 是 | |
| 工具调用（bash） | `bash.ts` renderer：`$ {command}` 粗体标题（非字符串 command → error 色 `[invalid arg]`，空/缺失 → toolOutput 色 `...`）+ muted ` (timeout Ns)`（truthy 判断，保留小数）；输出未展开时预览尾部 5 视觉行（`BASH_PREVIEW_LINES`=5，`truncateToVisualLines` 词边界 wrap）+ 前导空行 + `... (N earlier lines, ctrl+o to expand)`；渲染前剥离结果文本里的截断 footer（`\n\n[Showing ... Full output: path]`，避免与 warning 行重复）；muted `Elapsed {x.x}s`（partial 期间每秒刷新）/ `Took {x.x}s`（完成，`formatDuration` = `(ms/1000).toFixed(1)`，半进位舍入）；截断警告 `[Truncated: ...]`/`[Full output: ...]` | `render_bash_tool_block`：同款标题（`BashCommandArg` 三态 + f64 timeout）且词边界折行（TS `Text` wrap，长命令跨多行，`block_height` 同步折行计数）；`bash_display_text` 先剥 footer 再尾部 5 视觉行（`visual_lines` 词边界 wrap，tab→3 空格）；`Elapsed`/`Took` + `format_duration`（tick 刷新）；warning 色截断警告（`details.truncation` 经 bridge 传入，maxBytes 缺省回退 50KB）；输出为空（含纯空白）时不渲染标题后空行 | 是 | |
| 工具调用（read） | `formatReadCall`：`read {path}{:range}`（`read` 粗体 + accent path + warning 范围）；`formatReadResult` 未展开且非错误返回空（仅标题）；展开/错误时渲染前 10 行 + 尾部提示 + 截断警告（`[First line exceeds ...]`/`[Truncated: showing N of M lines (N line limit)]`/`[Truncated: N lines shown (X limit)]`） | `render_read_tool_block`：同款标题且词边界折行（长路径跨多行，`block_height` 同步折行计数）；`read_content_visible`（展开或 Failed）才渲染内容（前 10 raw 行词边界 wrap + 尾部提示）+ `read_warning_text` 三种警告同款 | 是 | |
| 工具调用（grep） | `formatGrepCall`：`grep /{pattern}/ in {path} ({glob}) limit {n}`；输出预览 15 raw 行（Text 词边界 wrap）+ 截断警告 `[Truncated: N matches limit, X limit, some lines truncated]`（", " 连接） | `render_grep_tool_block`：同款标题且词边界折行（长 pattern/path 跨多行，`block_height` 同步）+ 15 raw 行 wrap + `grep_warning_text` 同款（`match_limit_reached`/`lines_truncated` 经 bridge 传入） | 是 | |
| 工具调用（write） | `formatWriteCall`：`write {path}`（`write` 粗体 + `renderToolPath` accent path，非字符串 path → error `[invalid arg]`，空/缺失 → toolOutput `...`）；空行 + `args.content` 前 10 行（toolOutput 色，词边界 wrap） + `... (N more lines, M total, ctrl+o to expand)`（含 total）；非字符串 content → error `[invalid content arg - expected string]`；`normalizeDisplayText`（去 `\r`）+ `trimTrailingEmptyLines` + `replaceTabs`（→3 空格）；空 content 仅标题；`formatWriteResult` 成功返回空、错误时 error 色输出 | `render_write_tool_block`：同款标题（`WritePathArg`/`WriteContentArg` 三态）且词边界折行（长路径跨多行，`block_height` 同步）+ 前 10 行 wrap + 带 total 的尾部提示 + 空/缺失 path `...` + content 标准化 + 错误结果 error 色输出；无语法高亮（TS 仅在 `getLanguageFromPath` 命中时高亮，Rust 工具渲染器不解析语言，统一走非高亮分支） | 是 | |
| 工具调用（edit） | `formatEditCall`：`edit {path}` + 专用 diff widget 渲染 | `render_edit_tool_block`：`edit {path}` 标题（词边界折行，`block_height` 同步）+ diff 文本（toolOutput 色） | 否 | diff widget（行号/着色/折叠）未复刻——diff 文本内容一致，样式为纯文本（见 DEVIATIONS.md TUI 条目） |
| 工具调用（fallback，无 renderer） | `formatToolExecution`：toolName 粗体 + 空行 + `JSON.stringify(args, null, 2)` + 空行 + 输出（`toolOutput` 色，未展开时前 10 raw 行 + 尾部 `... (N more lines, ctrl+o to expand)`），无计时器 | `render_fallback_tool_block`：同款（标题/args/输出均词边界 wrap，标题长时增高，`block_height` 同步折行计数；args 与输出间空行，10 行 + 尾部提示） | 是 | |
| 工具输出清洗 | `getTextOutput`：`sanitizeBinaryOutput(stripAnsi(text)).replace(/\r/g, "")` 后再渲染 | `set_tool_output` 统一 `sanitize_output_text`（strip ANSI + 控制字符过滤 + 去 `\r`），bash/read/grep/edit/fallback 共用 | 是 | |
| 工具输出换行 | TS `Text` 渲染器词边界 wrap（`wrapTextWithAnsi`），tab→3 空格，每行 trimEnd | `visual_lines` 词边界 wrap（`break_long_token` CJK 感知、tab→3 空格、trimEnd） | 是 | |
| 工具输出颜色 | 统一 `toolOutput` 色（bash 与 fallback renderer 均不按 diff 着色） | 统一 `toolOutput` 色（diff +/- 着色已移除） | 是 | |
| 工具状态色 | pending/success/error 三态背景 `toolPendingBg`/`toolSuccessBg`/`toolErrorBg` | `tool_bg()` 三态同色 | 是 | |
| assistant 文本 | `AssistantMessageComponent`：markdown 纯文本（outputPad=1） | `render_assistant_block`：markdown 纯文本 | 是 | |
| assistant thinking | thinking 块渲染为 `thinkingText` 色 + 斜体 markdown | `render_assistant_block` thinking 段：`thinkingText` + ITALIC | 是 | |
| 终止原因提示 | `stopReason === "length"` → `Response was truncated before completion.`；`aborted` → `Operation aborted`/errorMessage；`error` → `Error: {msg}`（error 色，前有空行） | `StopReason` 三态同文案同色 | 是 | |
| 系统消息 | 状态通知为 dim/muted 纯文本 | `render_system_block`：muted 纯文本 | 是 | |
| 块间距 | 每个块前有 Spacer(1)（用户/工具/assistant 内部） | gap_after=1（user/tool/system/header），assistant 无前置空行 | 否 | 见 DEVIATIONS.md TUI 条目（assistant 前置空行未复刻，历史布局决定） |

## Dock

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 状态区 | `Loader`：`["", spinner + message]`（accent spinner + muted 文案） | `render_status`：空行 + spinner 行（busy 时） | 是 | |
| 编辑器 | `CustomEditor`：`─` 边框（borderMuted），内容随输入增长，`max(5, 30% 行高)` | `render_input`：`─` 上下边框 + 内容行 + 光标跟随 | 是 | |
| slash 菜单 | `SelectList`（`Editor::render` 在**下边框之后**输出候选行；无边框/标题，`→ ` 前缀 + 整行 accent 选中，muted 描述对齐主列，slash 主列 12..32 / 路径 32，最多 5 行 + `(n/m)`，截断无省略号，描述仅 `width>40` 且余宽 >10 时显示）。候选内容来自 `BUILTIN_SLASH_COMMANDS`：label = 命令名（不带 `/`），描述 = `argumentHint — description` | `Completer::render_rows` 逐分支同款（`render_input` 在下边框后渲染菜单）；`CompletionCommand` 字段同 TS `SlashCommand`（`name`/`description`/`argument_hint`），`build_completion_commands` 从 `builtin_slash_commands()` 过滤已支持命令（未移植选择器类命令不列出） | 是 | 命令集是 pi-rs 支持子集（未移植选择器类命令，见 DEVIATIONS.md） |
| footer line 1 | `pwd (branch) • sessionName`（dim；`formatCwdForFooter` 用 `resolve`+`relative`，只缩写 HOME 本身及其后代，`~` 替换） | `render_footer` line 1 同款：`format_cwd_for_footer` 词法 resolve/relative，兄弟路径不缩写，HOME 空串回退 `USERPROFILE` | 是 | |
| footer line 2 | `↑in ↓out Rcache Wcache CH% $cost ctx%/window (auto)`（dim，context 阈值着色 error>90/warning>70，`?/window` 未知态；`cost \|\| usingSubscription` → 订阅加 ` (sub)`；`PI_EXPERIMENTAL=1` 加 `• xp`）+ 右对齐 `(provider) model • thinking`（仅 `getAvailableProviderCount() > 1` 显示 provider；stats 超宽 `truncateToWidth(..., "...")`；context 百分比不 clamp） | `render_footer` line 2 同款（`format_tokens` 与 TS `formatTokens` 逐分支一致，1 位小数走 `toFixed` 半进位；`using_subscription`/`available_provider_count`/`experimental` 由 interactive 回填；`truncate_spans_to_width` 追加 dim `...`） | 是 | |
| footer line 3 | 扩展状态行（`getExtensionStatuses()`，按 key 排序 + `sanitizeStatusText`） | 无 | 否 | Rust 无 footer data provider 等价物；`set_status` 走 system 消息通道（见 DEVIATIONS.md 扩展 UI / footer line 3 条目） |

## 交互

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| Ctrl+O | `app.tools.expand`：展开 header + 全部工具输出 | `Msg::ToggleToolExpansion`：切换 header 展开态 + 工具块强制 Expanded | 是 | |
| Ctrl+T | `app.thinking.toggle`：隐藏/显示 thinking 块并持久化 | 切换 `Model.hide_thinking` + `Msg::SetHideThinking` + `AgentCmd::SetHideThinkingBlock`（system 提示 hidden/visible） | 是 | |
| Ctrl+L | `app.model.select`：打开模型选择器 | 打开可搜索模型选择器（`AgentCmd::OpenModelSelector`），不再清屏 | 是 | |
| Shift+Tab / Ctrl+Shift+P / Ctrl+S | 循环 thinking / 反向循环模型 / 保存 thinking 为默认 | `BackTab` → CycleThinkingLevel；`Ctrl+Shift+P` → CycleModel("previous")；Chat 内 `Ctrl+S` → SetDefaultThinkingLevel | 是 | |
| Ctrl+C | `app.clear` → `handleCtrlC`：500ms 内连按两次 shutdown，否则清空编辑器（setText 同时 cancelAutocomplete） | 同款（仅 Chat 模式）：第一次清空 + 关补全弹窗；run 进行中额外返回 `Cmd::AbortRun`；500ms 内第二次返回 `Cmd::Quit`；计时状态统一由 `pi_tui::Model.last_ctrl_c` 持有 | 是 | |
| Esc | `onEscape`（永不退出）：自动重试退避 → abortRetry；压缩中 → abortCompaction；流式/工具运行 → 中断并还原排队消息；bash 运行 → abortBash；空闲 → no-op（默认 tree 选择器未实现） | 同款状态转移全部在 `pi_tui::app::handle_key`（Chat 模式）中判定，经 `Cmd::AbortRetry` / `AbortCompaction` / `AbortRunAndClearQueues` / `AbortBash` 交宿主执行；补全弹窗打开时只关弹窗 | 是 | 见 DEVIATIONS.md（空闲双击 Esc 的 tree 选择器未实现） |
| Ctrl+D | 空编辑器时 `app.exit` → shutdown（CustomEditor 非空时交给编辑器 deleteCharForward，默认绑定 ctrl+d） | app 级拦截已**彻底移除**：不退出，恒为编辑器 readline `delete-char-forward`（空输入 no-op）；仅 Chat 模式生效 | 是（有意偏差，见 DEVIATIONS.md） | 用户要求移除 app 级 Ctrl+D 拦截 |
| 编辑器光标键位 | `tui.editor.cursorLeft` = `left`/`ctrl+b`；`cursorRight` = `right`/`ctrl+f`；`cursorWordLeft` = `alt+left`/`ctrl+left`/`alt+b`；`cursorWordRight` = `alt+right`/`ctrl+right`/`alt+f`（`packages/tui/src/keybindings.ts`）；bash 中止 = `Esc`（`session.abortBash()`），无应用级 Ctrl+B 绑定 | `classify_key_event`（vendored kernel）同款映射；interactive 层不再拦截 `Ctrl+B`（曾误映射为 `AbortBash`） | 是 | 回归修复见 PORTING_MISTAKES（interactive.rs `Ctrl+B`） |
| Ctrl+V | `app.clipboard.pasteImage` → `handleClipboardPaste`：先读图片（有则写临时文件 `pi-clipboard-{uuid}.{ext}` 并插入其路径），否则读文本 → `handlePaste`（归一化换行/制表符、过滤非打印字符、文件路径前补空格、>10 行或 >1000 字符折叠成 `[paste #N +N lines]` marker，提交时展开）；失败静默 | `read_clipboard_image()`（arboard 原生剪贴板 → 重编码 PNG）→ `write_clipboard_image_temp_file()` → `insert_str(path)`；无图则 `read_clipboard_text()` → `handle_paste`（同款）；仅 Chat 模式 | 是 | 图片经 `arboard` 而非 TS 原生 addon，行为等价（RGBA→PNG 重编码） |
| Ctrl+X | `app.message.copy` → `handleCopyCommand({preferSelection:true})`：fullscreen 且 `!copyOnSelect` 且有选区时复制**选区**，否则复制最后一条 assistant 消息；alt screen 上 flash "Copied!" | 同款分支：`!copy_on_select` 且有选区 → `Cmd::CopySelection(选区)`，否则 `Cmd::CopyLastMessage`；均 system 消息回显；仅 Chat 模式 | 是 | flash 换成 system 消息（Rust 无 flash 概念，见 DEVIATIONS.md） |
| `/copy` | slash 命令 → `handleCopyCommand`（清空编辑器） | slash_command 清空编辑器 → 同一 `AgentCmd::CopyLastMessage` 任务 | 是 | |
| 块折叠 / Ctrl+F | 无（工具/消息平铺渲染） | 无（已移除） | 是 | 见 DEVIATIONS.md 块折叠条目 |
| 工具输出截断 | fallback：未展开时前 10 行 + `... (N more lines, ctrl+o to expand)`（`FALLBACK_PREVIEW_LINES`=10），展开时全部 | `FALLBACK_PREVIEW_LINES`=10 + 同款提示（muted 文案 + dim 键名），Ctrl+O 展开 | 是 | |
| 工具执行 | 无审批门：`beforeToolCall` 仅用于扩展 dispatch，工具调用直接执行 | 无审批门：approval_hook 不安装，工具调用直接执行 | 是 | 无审批门（见 DEVIATIONS.md） |
| 滚动 | ScrollView scrollBy/scrollTo + `tui.altScreen.top/bottom` = `home`/`end`；plain `g`/`G` 是普通字符（编辑器插入） | `ScrollUp/ScrollDown/ScrollToBottom` + 空输入时 `Home`/`End` 滚到顶/底；`g`/`G` 始终插入（曾误加 `gg`/`G` 滚动，吞掉首个 `g`，已移除） | 是 | 修复见 PORTING_MISTAKES（pi-tui `gg`/`G`） |
| 流式输出 + 手动滚动 | 追加/流式增长不改变 `followingEnd`；不跟随时 `scrollTop` 保持锚点（内容只向下增长），查看历史不受流式输出影响 | 追加消息/流式 delta 不修改 `auto_scroll`；手动滚动后 `scroll_offset` 锚定内容行（见 PORTING_MISTAKES #40） | 是 | |
| 跳回最新指示器 | 不跟随时在转录最后一行居中显示 ` ↓ Jump to latest message · End `（`selectedBg` 背景 + `text` 前景，超宽裁剪）；点击标签 `scrollToBottom`，点击旁侧仍进入选择 | 不跟随时在 body 最后一行居中绘制同款标签（`selected_bg` + `text`），`scroll_to_end_rect` 记录点击热区；命中点击恢复跟随，未命中走原有选区逻辑 | 是 | |
| 鼠标拖选复制 | `handleSelectionMouseEvent` release：`copyOnSelect` 时 `copySelectionToClipboard()` | `handle_mouse` release → `Cmd::CopySelection(text)`，宿主写系统剪贴板 | 是 | 成功/失败用 system 消息而非 flash（见 DEVIATIONS.md） |
| 选区高亮 | `applySelectionHighlight`（`\x1b[7m`，每个 SGR `m` 后重发） | `apply_selection_highlight` 对选中 cell 加 `Modifier::REVERSED` | 是 | |
| 双击选词 | `getWordSelection`：`Intl.Segmenter` word 粒度 + `/`/`-` 连词合并 | `word_range`：UAX #29 word bounds + `/`/`-` joiner | 是（有意偏差） | CJK 无词典分词（见 DEVIATIONS.md） |
| 三击选行 | `getLineSelection`：整行 | `line_range` 整行 | 是 | |
| 列吸附 | `getGraphemeCellRange` 吸附 grapheme 边界（CJK/emoji/组合字） | `columns_for_row` + `slice_columns`（unicode-segmentation + unicode-width） | 是 | |
| 复制文本 | 逐行 `sliceByColumn(strict)` + `trimEnd` + `\n` 连接 | `extract_text` 同款 | 是 | |
| 拖拽边缘自动滚动 | `setInterval(50ms)` 每步滚一行并延伸焦点 | tick 驱动（100ms）`selection_auto_scroll` | 是（有意偏差） | 节奏差异（见 DEVIATIONS.md） |
| 焦点丢失 | `FOCUS_OUT` 仅取消**按下中**的选择；已完成的选区保留 | `Msg::FocusLost` 仅在 `press_active` 时 `clear()` | 是 | |
| copyOnSelect=false | 保留选区不复制；`hasActiveSelection`/程序化复制可用 | 同款 | 是 | |
| 屏幕空间选择（dock/输入框） | 非滚动区用 `previousScreen` 作源文本 | `SelSpace::Screen` + `screen_lines`（每帧快照） | 是 | |
| 组件级鼠标分发 / OSC 8 链接 / 右键粘贴 / 编辑器点选光标 | `handleMouseEvent` 先分发组件，再退回全屏选择 | 无 | 否 | 见 DEVIATIONS.md（全屏选择以外未移植） |

## 数据流（pi-coding-agent → pi-tui）

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 工具 args | `ToolExecutionComponent(args)` 渲染 `JSON.stringify(args, null, 2)` | `AgentEvent::ToolStart(call_id, name, args_json)` → `Msg::ToolStart` | 是 | |
| thinking 流 | `thinking_delta` 事件 → thinking 块逐 delta 渲染 | `ThinkingDelta` 事件桥 → `Msg::StreamThinking` → `Message::append_thinking`（与正文共用增量 markdown 管线）；`MessageEnd` 最终快照覆盖，空终态不擦除已流式内容 | 是 | 补回归测试 `streaming_thinking_deltas_render_and_survive_empty_message_end` |
| thinking 折叠显示 | `hideThinkingBlock` / Ctrl+T `app.thinking.toggle`：隐藏时显示斜体 thinkingText `Thinking...` 标签；设置持久化 | `Model.hide_thinking` + `Msg::SetHideThinking`：隐藏时不渲染 thinking 内容，改渲染单行 `Thinking...`（沿用 thinkingText 斜体）；Ctrl+T 切换并写 settings | 是 | |
| 终止原因 | `Done`/`Error` 事件携带 `stopReason`/`errorMessage` | `MessageEnd` 携带 `stop_reason`/`error_message` | 是 | |
| footer 数据 | `FooterComponent` 从 session entries 累计 usage totals + `getContextUsage()` | `usage_totals_from_entries()` + `refresh_status()`（1s 节流，run 间查询） | 是 | 刷新节流 1s（TS 每次 message_end 更新） |

## 剪贴板（`src/clipboard.rs`）

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 写（macOS） | 原生 addon setText → pbcopy | `pipe_to("pbcopy")`（远程会话先 OSC 52） | 是（有意偏差） | 通道顺序差异见 DEVIATIONS.md 剪贴板条目 |
| 写（Windows） | 原生 addon setText → clip | `pipe_to("clip")` | 是（有意偏差） | 同上 |
| 写（Linux） | termux-clipboard-set（TERMUX_VERSION）→ wl-copy（Wayland，spawn + 等退出码）→ xclip → xsel（X11，需 DISPLAY） | 同款顺序；无 DISPLAY 也试 xclip/xsel | 是（有意偏差） | 同上 |
| 写（OSC 52） | `\x1b]52;c;{base64}\x07`，`Buffer.toString("base64")`，>100k 编码字符丢弃；远程或全失败时发出 | 同款序列 + 手写 RFC 4648 base64（测试向量对齐），>100k 丢弃 | 是 | |
| 读（macOS/Windows） | 原生 addon getText（null on fail） | pbpaste / `powershell Get-Clipboard -Raw`（None on fail） | 是（有意偏差） | 见 DEVIATIONS.md 剪贴板条目 |
| 读（Linux） | Wayland：wl-paste --no-newline --type text；否则原生 addon | wl-paste → xclip → xsel | 是（有意偏差） | 同上 |
| 失败语义 | 读静默 null；写全通道失败 throw `Error("Failed to copy to clipboard")` | 读静默 None；写全通道失败 `Err` → interactive 模式 system 消息 | 是 | |
| App-owned 选区复制（`Cmd::CopySelection` → `AgentCmd::CopySelection`） | TS `copySelection` 注入回调 → 原生剪贴板 + flash | `pi_tui::clipboard::copy_to_clipboard`（与 Ctrl+X 同通道） | 是（有意偏差） | 反馈用 system 消息（见 DEVIATIONS.md） |
| 对话框 Editor（AppMode::Editor）剪贴板 | TS dialog editor 自身处理 ctrl+c/v/x（复制选区/粘贴/剪切） | vendored textarea 原生处理（`SystemClipboard` provider：ctrl+v 粘贴、ctrl+x 剪切选区、鼠标选复制），应用级快捷键不拦截 | 是 | |

## 主题（theme，`src/theme.rs` + `src/components/markdown.rs`）

对照基准：见根目录 [`.version`](../../.version)（`packages/coding-agent/src/modes/interactive/theme/`）。

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| Theme token 集 | `ThemeColor` + `ThemeBg` 共 52 个 token，dark/light 两套（`dark.json`/`light.json` 解析 `vars`） | `Theme` 52 个字段；dark = `Theme::default()`，light = `Theme::light()`，逐 token 对齐原版两套 JSON | 是 | |
| markdown 调色板 | `getMarkdownTheme()` 从全局 `theme` 取 `md*` token（heading/link/code/codeBlock/quote/hr/listBullet） | `style_from_theme(&Theme)` 同映射 | 是 | |
| markdown 随主题切换 | `/theme` 换全局 `theme`，所有 markdown 下次渲染换色 | `Markdown::with_theme`/`set_theme`（`StreamingMarkdownRenderer::set_style` 全量重渲）；`Msg::SetTheme` 遍历所有 message 重染 | 是 | |
| 代码块语法色 | highlight.js + `buildCliHighlightTheme()`（`syntax*` token） | syntect + `syntect_theme()`（同一组 `syntax*` token，TextMate scope 近似映射） | 是（有意偏差，见 DEVIATIONS.md） | highlight.js 类别 vs syntect scope 分类体系不同 |
| thinking 分级边框色 | `getThinkingBorderColor(level)` → `thinkingOff…thinkingMax` | `Theme::thinking_level_color(level)` 同映射（未知 → off） | 是 | |
| 终端亮/暗检测 | TS `getThemeForRgbColor`（luminance ≥ 0.5）+ `detectTerminalBackgroundFromEnv` | `detect.rs` 同阈值 + 同 COLORFGBG 解析 | 是 | 注意这是基线版本语义；TS 后续版本改为 WCAG/`terminalAppearance`，超出当前基准 |
| 自定义主题加载 / 主题列表 / 热重载 | `loadThemeFromPath` / `getAvailableThemes` / `startThemeWatcher` | 内置主题列表（dark/light）+ 交互选择器已实现；自定义主题 JSON 加载与热重载仍未做（`get_custom_themes_dir()` 已定义但未接线） | 否 | 自定义主题文件加载未移植（见 DEVIATIONS.md） |
| `/theme` 命令 | 打开主题选择器，可预览/切换并持久化 | 无参打开 `ThemeSelector`（dark/light，↑↓ 实时预览、Esc 还原、Enter 持久化）；带参按前缀切换并持久化 | 是（内置主题） | 自定义主题仍缺（见 DEVIATIONS.md） |

## 补全 / 输入（2026-11-10）

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 补全应用 | `applyCompletion` 保留光标后的文本并返回新光标列；slash 加空格、`@` 文件加空格/目录不加、参数不加 | `CompletionInput{value,cursor_byte}` + `apply_completion` 返回 `(String, usize)`；`Input::set_value_preserving_pastes_with_cursor` | 是（2026-11-10） | 公开签名变化见 `PORTING_MISTAKES.md` #39 |
| Tab 强制路径补全 | 非 `@` 前缀走 readdir `getFileSuggestions` | `parse_path_prefix` 的 `is_at` 不再被 `force` 覆盖 | 是（2026-11-10） | #33 |
| Ctrl+J | `tui.input.newLine` 插入换行 | 在 readline chord 之前拦截并插入 `\n` | 是（2026-11-10） | #32 |
| SelectList 可视行数 | 构造参数 `maxVisible`，以选中项居中 | `with_max_visible`（默认 5），渲染时限制高度并设置 offset | 是（2026-11-10） | #34 |
| 无效工具参数 | `str()` 对非字符串返回 null → `[invalid arg]` | `StrArg` 区分 Invalid/Empty/Text，read/edit/grep 标题按 TS 渲染 | 是（2026-11-10） | #36 |
| footer 数值 | `toFixed(1/3)`，精确 tie 远离零 | `text_utils::to_fixed` | 是（2026-11-10） | #37 |
| 模糊文件排序 | score → 深度 → 长度 → localeCompare | 同左（字符串比较为字节序） | 是（ASCII 路径） | #35 |
| 模糊匹配首字符 | 首字符命中获得 consecutive bonus | 同左 | 是（2026-11-10） | #31 |
