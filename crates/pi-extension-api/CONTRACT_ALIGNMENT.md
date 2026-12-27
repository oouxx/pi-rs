# pi-extension-api 契约级对齐表

> 对齐基准：见根目录 [`.version`](../../.version)。
> 结构性的实现差异（程序化注册 vs 文件驱动加载、V8 shim、无热重载）登记在根目录
> [`DEVIATIONS.md`](../../DEVIATIONS.md) 的「扩展系统」小节，本文件只记录**公开 API 与
> 事件语义**的契约。

本 crate 是扩展系统的对外 API 层：TS 侧对应 `packages/coding-agent/src/core/extensions/`
的 `types.ts`（事件与结果类型）、`runner.ts`（分发器）与 `ExtensionRunner` 的公开面。

## 核心公开面

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| 扩展注册 | `pi.on(event, handler)` / `pi.registerTool/Command/Shortcut/Flag` 由加载器驱动 | `HookHandler` trait：`name`/`priority` + `register_tools`/`register_commands`/`register_shortcuts`/`register_flags` + 各 `on_*` hook，`ExtensionRegistry::register(Box<dyn HookHandler>, SourceInfo)` | 是（接口语义） | 注册方式本身是结构性偏差，见根 DEVIATIONS「扩展系统」 |
| 分发顺序 | 按 priority 排序，modifying hook 顺序执行、首个 Cancel 生效；通知类并行 | 同左（`HookRunner` 按 `priority()` 降序，`run_*` 顺序、`fire_*` 并行） | 是 | |
| `context` 相位 | handler 只见对话（无 system 消息），Pi 跑完用 `getCurrentSystemMessage` 补回 prompt/工具声明 | 同左（`run_on_context`） | 是 | 修复见 PORTING_MISTAKES.md #145 |
| `context_with_system` 相位 | 在 `context` 之后运行，看到完整 transcript，结果原样生效；丢掉首条 system 要报错 | 同左（`on_context_with_system` + `run_context_with_system` 返回违规 handler 名） | 是 | 同上 |
| `turn_end` / `agent_before_settle` 边界 | `emitBoundary(baseEvent, buildContext)`；handler 返回 `{entries, continue}`；`turn_end` 不参与普通 `emit()` | `run_boundary(BoundaryKind, BoundaryState, build_context)` + `BoundaryState`/`BoundaryResult`；void `on_turn_end` 通知保留 | 是（有意偏差：void `on_turn_end` 保留） | 见根 DEVIATIONS 扩展边界条目 |
| `cache_warming_decision` | handler 可返回 `{action}` 覆盖 pi 的判断 | 同左（`on_cache_warming_decision` + `fire_cache_warming_decision`，最后一个非空生效） | 是 | |
| `user_bash` | fail-closed：handler 抛错或返回非法结果即中止；返回 `undefined` 继续传播 | 同左（`on_user_bash` 返回 `Option<UserBashResult>`，非法结果 fail-closed）；`{operations}` 形式不支持 | 是（`operations` 除外） | 见根 DEVIATIONS `user_bash operations` |
| 工具参数 schema | 注册期拒绝无 object schema 的工具（#9300） | `ExtensionRegistry::validate_tools()` 逐条返回违规消息，`sdk.rs` 并入 `ExtensionsResult.errors`，会话丢弃该工具 | 是（Rust 为程序化注册，取「拒绝工具 + 上报」） | 修复见 PORTING_MISTAKES.md #148 |
| 事件/结果类型导出 | 包入口导出 hook 事件与结果类型（#9642） | 全部 `pub`（`lib.rs` 重导出 `hook::*` 与各事件类型） | 是 | |
| `ExtensionUIContext` 方法面 | `notify`/`setStatus`/`setWidget`/`setTitle`/`select`/`confirm`/`input`/`editor`/`setEditorText`/`getEditorText`/`pasteToEditor`/`setWorkingMessage`/`setWorkingVisible`/`setWorkingIndicator`/`setHiddenThinkingLabel`/`setFooter`/`setHeader`/`custom`/`onTerminalInput`/`addAutocompleteProvider`/`setEditorComponent`/`getEditorComponent`/主题系列 | `notify`/`set_status`/`set_widget`（含 `placement`）/`set_title`/`select`/`confirm`/`input`/`editor`/`set_editor_text`/`get_editor_text`/`set_working_message`/`set_working_visible`（后四项 2026-10-26 补齐） | 部分一致 | 仍缺的是需要组件树的：`custom`、`set_footer`/`set_header`、`on_terminal_input`、`add_autocomplete_provider`、`set_editor_component`/`get_editor_component`、`set_hidden_thinking_label`/`set_working_indicator`、主题查询；见根 DEVIATIONS「扩展 UI」 |
| `session_before_compact` | `SessionBeforeCompactEvent{preparation, branchEntries, customInstructions, reason, willRetry, signal}` → `SessionBeforeCompactResult{cancel?, compaction?}`；派发在 `prepareCompaction` 之后 | 同左：`SessionBeforeCompactEvent`（preparation/branch_entries/custom_instructions/abort，跨 crate 用序列化 JSON 承载）+ `SessionBeforeCompactResult{cancel, compaction}`，`compaction` 短路摘要生成并记 `fromExtension` | 是（2026-10-26） | 见 `pi-coding-agent/PORTING_MISTAKES.md` #163 |
| `ui.confirm` 的 `opts` | `confirm(title, message, opts?: {signal, timeout})` → `Promise<boolean>` | `confirm(title, message) -> bool`（同步；不接 `opts`） | 否（签名更窄） | TS 为 async + opts；Rust 保持同步 `Fn` 以免波及所有调用点，`opts.timeout`/`signal` 暂无入口（RPC 侧靠对话自身超时兜底） |
| `ui.editor` | `editor(title, prefill?) → Promise<string \| undefined>` | `editor(title, prefill)` 返回 `Future<Option<String>>`；TUI 用多行编辑器 dock（Enter 提交 / Shift+Enter 换行 / Esc·Ctrl+C 取消），RPC 走 `{method:"editor"}` 请求，ACP/no-op 返回 `None` | 是（2026-10-26 补齐） | 见 `pi-coding-agent/PORTING_MISTAKES.md` #159 |
| 工具输出 `content` 形状 | TS `AgentToolResult.content` 是 `(TextContent \| ImageContent)[]`，返回裸 JSON 在编译期就不合法 | `ToolCallOutput.content: Vec<Value>` 保留动态 JSON；宿主转换时把非 `ContentBlock` 项降级为 text block（JSON/字符串原样保留），不再静默丢弃；新增 `ToolCallOutput::text()` 构造器 | 是（行为兜底；类型更宽） | issue #2；见 `pi-coding-agent/PORTING_MISTAKES.md` |
| `ctx.mode` | `ExtensionMode = "tui" \| "rpc" \| "json" \| "print"`；runner 默认 `"print"`，interactive 设 `"tui"`，RPC 设 `"rpc"`，print 模式按输出设 `"json"`/`"print"` | 同左（`extension_mode::{TUI,RPC,JSON,PRINT}` 常量；`ExtensionContext::new` 默认 `"print"`，interactive/RPC/print 三条路径各自 `set_extension_mode`） | 是（2026-11-10） | 此前取值是 `"tui"/"cli"/"headless"`、默认空串且只有 interactive 设置，见 `pi-coding-agent/PORTING_MISTAKES.md` #249 同批修复 |
| `tool_result` 事件/结果 | `ToolResultEvent{toolCallId, toolName, input, content, details, isError, usage?}` → `ToolResultEventResult{content?, details?, isError?, usage?}`，后一个 handler 看到前一个的修改 | 同左（`ToolResultHookEvent` + `ToolResultHookPatch`，`run_on_tool_result` 顺序叠加，`after_tool_call` 同样收到完整事件），`usage` 落到 `AfterToolCallResult.usage` | 是（2026-11-10） | 见 `pi-coding-agent/PORTING_MISTAKES.md` #249 |

## `before_tool_call` 的 abort 信号与 `terminate` 提示（2026-12-27）

| 行为场景 | TS 版本行为 | Rust 版本行为 | 是否一致 | 差异原因（如有） |
| -------- | ----------- | ------------- | -------- | ---------------- |
| `before_tool_call` 拿到 run 的 abort 信号 | TS `tool_call` 事件的 handler 拿到 `signal: AbortSignal`（与本次 run 同源），可 `signal.addEventListener("abort", …)` 唤醒等待中的审批 UI | `HookHandler::before_tool_call(tool_name, args, ctx, signal: Option<watch::Receiver<bool>>)`；`HookRunner::run_before_tool_call(.., signal)` 按 handler 克隆转发；工具名/参数/`ctx` 参数与返回值语义不变 | 是（信号形态为 Rust `watch` 通道，见 `wait_aborted`） | Rust 侧无 `AbortSignal`；`Option<watch::Receiver<bool>>` 是 `pi-extension-api` 既有的中止信号约定（`ToolInvocation::abort` 同款）。`None` = 调用方没接 run 生命周期（headless/测试） |
| 阻止结果附带 `terminate: true` | TS blocked 结果可带 `terminate: true`（本轮工具批次全为 terminate 时跳过后续模型请求） | `HookResult::Blocked(HookBlock { reason, terminate })`（新增变体）；其它 hook 把它当普通 `Cancel` 处理（`terminate` 被丢弃），`before_tool_call` 的 `Blocked` 透传到 `BeforeToolCallResult { block: true, reason, terminate }` | 是（新增变体，`Cancel(String)` 保持原样） | `Cancel(String)` 无法承载 `terminate`，而所有 hook 共用 `HookResult`，故以新变体承载、按 hook 语义收敛 |
