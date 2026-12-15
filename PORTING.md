# PORTING.md — pi (TypeScript → Rust) 移植映射规范

本文件是 `earendil-works/pi` monorepo（TypeScript）移植为 Rust workspace 的**跨
crate 共用映射规范**。后续每一次"这段 TS 该怎么翻译成 Rust"的判断，都应先查本
文件的映射表与陷阱表，而不是每个模块重新拍板——否则同一种 TS 模式在不同文件里
会被翻成不一致的 Rust 写法。

模式映射来自现有 Rust 代码实际采用的约定；
高危陷阱表来自 `PORTING_MISTAKES.md` 里登记过的回归 bug（每条标注对应编号，便于回溯）。

---

## 1. Crate 映射与依赖方向

| Crate             | 对应源码目录（TS）             | 职责一句话                                                |
| ----------------- | ------------------------------ | --------------------------------------------------------- |
| `pi-ai`           | `packages/ai`                  | 统一多 Provider LLM API（OpenAI/Anthropic/Google 等）     |
| `pi-agent-core`   | `packages/agent`               | Agent 运行时：状态机、工具调用循环、事件流                |
| `pi-coding-agent` | `packages/coding-agent`        | 内置工具集（read/write/edit/bash/grep/find/ls）+ 扩展系统 |
| `pi-cli`          | （coding-agent 的 CLI 入口）   | CLI 二进制入口                                |
| `pi-extension-api`| （coding-agent 的扩展 API 抽出）| 扩展侧公开 API 类型（RegisteredCommand/Tool/Shortcut…）  |
| `pi-extensions`   | （内置扩展实现）               | 随仓库分发的内置扩展                                      |
| `pi-tui`          | `packages/tui`                 | 终端 UI 渲染层——最小可用形态（Elm 架构 + ratatui 0.29 + vendored grok-build markdown 管线；组件层不复刻原版，见 DEVIATIONS.md） |

**依赖方向固定为单向，禁止反向依赖：**

```
pi-ai  ←  pi-agent-core  ←  pi-coding-agent  ←  pi-cli
                                  ↑
                          pi-extension-api
                          pi-extensions
```

`pi-ai` 不应该知道 `pi-agent-core` 的存在，以此类推。扩展 API 类型独立成
`pi-extension-api`，避免 `pi-coding-agent` 的内部实现泄露给扩展作者。

---

## 2. 模式映射表（TS → Rust）

| TS 模式                            | Rust 对应写法                                                       | 备注 / 项目实际采用位置                                    |
| ---------------------------------- | ------------------------------------------------------------------- | --------------------------------------------------------- |
| `field?: T`                        | `Option<T>`，配合 `#[serde(skip_serializing_if = "Option::is_none")]` | 见 `pi-ai/src/types.rs` 各 `Option` 字段                  |
| `type A = X \| Y`                  | `enum A { X(..), Y(..) }`                                           | 带数据的 union 用 tag                                     |
| `interface Provider { ... }`       | `trait Provider { ... }`                                            | trait-first，见 `pi-ai` Provider 抽象                     |
| `interface Foo { 字段... }`（数据）| `struct Foo { ... }` + `#[derive(Serialize, Deserialize)]`          | 数据型 interface → struct                                 |
| `?? defaultValue`                  | 显式 `match` / `unwrap_or_else(\|\| ...)`，**非** `unwrap_or(...)`  | 见陷阱表 #短路求值；`unwrap_or` 立即求值会执行不该执行的副作用 |
| `a ?? b` 无副作用                  | `unwrap_or(b)` 可用                                                 | 仅当 `b` 是纯值、无副作用时                                |
| `Promise<T>`                       | `async fn -> T` 或 `impl Future<Output = T>`                        |                                                           |
| `Promise.all([...])`               | `futures::join_all` / `tokio::join!`                                | 涉及事件顺序时见陷阱表 #async 并发顺序                    |
| `EventEmitter` / `.on(type, cb)`   | `tokio::sync::mpsc` 或 `broadcast` + `Stream`                       | 禁止用回调闭包硬翻译事件流                                |
| `agent.subscribe(handler)`         | `tokio::sync::mpsc` channel，事件枚举 `AgentSessionEvent`           | 见 `pi-agent-core` 事件流                                 |
| `throw new Error(msg)`             | `Result<T, E>` + `thiserror` 错误类型                               | 每个 crate 用 `thiserror` 定义自己的错误类型（见 §4）     |
| `try { ... } catch (e) { emitError }` | `match result { Ok(_) => ..., Err(e) => rpc_error(...) }`        | 禁止 `.ok()` 静默吞错（见陷阱表 #错误静默吞掉）           |
| `Map<K, V>`                        | `HashMap<K, V>` 或 `BTreeMap`（需有序时）                           |                                                           |
| `Set<T>`                           | `HashSet<T>`                                                        |                                                           |
| `readonly`                         | 无直接对应；用不提供 `&mut` 的 API 约束                             |                                                           |
| `as const` / 字面量联合            | `enum` + `#[serde(rename_all = "...")]`                             | 见 §3 serde 命名约定                                      |
| `Record<string, T>`                | `HashMap<String, T>` 或 `serde_json::Map<String, Value>`            | 动态键时用后者                                            |
| `any` / 动态类型                   | `serde_json::Value`，**单独标注为高风险点**                         | 见陷阱表 #动态类型                                        |
| 数值（number）                     | 视语义选 `i64`/`u64`/`f64`/`usize`，逐处确认截断意图                 | 见陷阱表 #数值截断                                        |
| `string | (TextContent \| ImageContent)[]`（多形态内容）| enum + 显式覆盖**两种**形态，不能只处理 string          | 见陷阱表 #多形态内容（PORTING_MISTAKES #68）              |

---

## 3. Serde 序列化命名约定（最高频真实陷阱）

TS 侧 JSON wire format 一律是 **camelCase**（`sourceInfo`、`firstKeptEntryId`、
`tokensBefore`、`argumentHint` …）。Rust struct 默认用 snake_case 字段名。这是
本项目**出现次数最多**的一类回归（见 PORTING_MISTAKES 多条 serde 命名不匹配）。

**强制约定：**

- 凡是要序列化给 TS 客户端 / 扩展 / RPC 消费的 struct/enum，**必须**加
  `#[serde(rename_all = "camelCase")]`（struct 字段、enum 变体）。
- TS 用 `{ type: "xxx", ... }` 的 tagged union → Rust 用
  `#[serde(tag = "type", rename_all = "camelCase")]`（注意：`rename_all` 在 enum
  上**只影响变体名/`type` 标签的值**，不影响变体内部字段名）。
- **enum 变体内部字段**要用 `#[serde(rename_all_fields = "camelCase")]`
  （serde ≥ 1.0.181）：tagged union 的字段名走的是这个属性，`rename_all` 管不到。
  真实踩过的坑：`SessionEntry`（PORTING_MISTAKES pi-coding-agent #153）、
  `AgentMessage` / `ContentBlock`（pi-agent-core PORTING_MISTAKES，"线上是
  snake_case，`--mode json` / RPC / TS 会话文件全不兼容"）。
- 给字段改名时**同时**加 `alias = "<旧 snake_case>"`，保证已写出的旧会话/配置
  仍能读（本项目会话文件是用户资产，不能因改名失效）。
- TS 的 `content: string | ContentBlock[]` 这类**对象或字符串简写**要用自定义
  `deserialize_with`（或 untagged 中转 enum）同时接受两种形态，否则 TS 写出的
  简写形态会反序列化失败——而会话加载路径若用 `.ok()` 忽略错误，就会**静默丢
  消息**（`AgentMessage::User`，2026-10-26 修复）。
- TS 用 `"user" | "project" | "temporary"` 这类小写字符串联合 → Rust enum 加
  `#[serde(rename_all = "lowercase")]`。
- optional 字段加 `#[serde(skip_serializing_if = "Option::is_none")]`，匹配 TS
  `field?: T` 在 `undefined` 时不输出键的行为。
- 单字段重命名用 `#[serde(rename = "argumentHint")]`（见 `BuiltinSlashCommand`）。

**项目实际范例：** `pi-ai/src/types.rs`、`pi-coding-agent/.../slash_commands.rs`
（`SlashCommandInfo` / `BuiltinSlashCommand`）、`rpc_types.rs`。

---

## 4. 错误处理约定

- 每个 crate 用 `thiserror` 定义自己的错误类型（项目已采用：`SessionError`、
  `CompactionError`、`BranchSummaryError`、`HarnessError`、`ExecutionError`、
  `EditError` 等）。
- **禁止 `.unwrap()` / `.expect()`**（测试代码除外）；用 `Result<T, E>` 显式
  传播。workspace 已用 `[workspace.lints.clippy]` 把 `unwrap_used`/`expect_used`
  设为 `warn`，`cargo clippy -- -D warnings` 下会变 error。
- **禁止静默 fallback / `.ok()` 吞错**：TS 里 `?? defaultValue` 或 `.catch()` 掩
  盖了"本不该发生"的情况时，Rust 侧要显式判断并返回 `Err`（或视原意图 panic），
  不能默默吞掉（见陷阱表 #错误静默吞掉、PORTING_MISTAKES #26）。
- 函数参数最多 3 个，超过用 struct 传参（对应 TS 的 options object）。

---

## 5. 高危陷阱表（"长得像但行为不同"的模式）

这类问题最危险：代码能编译、不立刻报错，只在特定输入下才表现出差异。下表前 4
条是 CLAUDE.md 阶段一预设的标准陷阱；**后续条目是本项目实际踩过并修复的，已回
填进本表**，每条标注真实出现过的 `PORTING_MISTAKES.md` 编号，复核者遇到同类代
码时可提前认出来。新发现的同类模式应同时补进本表（CLAUDE.md 4.3 要求）。

| # | 模式 | TS 行为 | Rust 天真翻译的坑 | 正确做法 | 实例 |
| - | ---- | ------- | ----------------- | -------- | ---- |
| 1 | 短路默认值 | `a ?? (sideEffect())`，`a` 非 null 时 `sideEffect()` 不执行 | `a.unwrap_or(side_effect())` 的参数**立即求值**，副作用永远执行 | `unwrap_or_else(\|\| side_effect())` | — |
| 2 | 数值截断 | `Math.trunc()` 向零取整；负数/小数要确认意图是"向零"还是"向下" | `as i64` 也向零截断，但若原意图是 `floor`，负数上结果不同 | 逐个数值转换点确认原意图 | #41/#42 硬编码常量（`128_000` 代替 `contextWindow ?? 0`）属同类数值取值偏差 |
| 3 | 数组/字符串越界 | JS 越界下标返回 `undefined`，不 panic | `slice[i]` 越界 panic；TS 可能依赖越界返回 undefined 的隐式逻辑 | 显式 `.get(i)` 返回 `Option`，逐处确认是否依赖了隐式行为 | — |
| 4 | async 并发顺序 | `Promise.all([...])` 调度细节与 `tokio::join!`/`join_all` 不完全一致 | 状态机对时序敏感处（事件流顺序）直译可能改变事件到达顺序 | 涉及并发顺序的模块做"事件序列对齐"，不能只看单测通过 | #20（双写 stdout 交错破坏 JSONL）、#21（signal handler 与主循环双重持有 session）、#62（`event.message` 指向旧引用导致持久化用错对象） |
| 4b | **跨通道事件顺序**（async 并发顺序的变体） | TS 单一事件流（回调/订阅按序到达） | Rust 把相关事件拆到多个 channel，`tokio::select!` 同时就绪时**随机**挑一个——后续状态变更（如 badge 写入）可能在目标行创建之前到达而被静默丢弃，行为在两种到达顺序下不同（flaky） | 不依赖到达顺序：状态变更先缓存（`HashMap`），目标行创建事件到达时重放/合并；或把相关事件合到同一通道保证顺序 | #109（工具审批 badge 与 tool 行分处 UI/agent 两通道，先到先丢）、#106（输出永不静止暴露的主循环重绘时机） |
| 5 | **serde camelCase vs snake_case** | TS wire 一律 camelCase | Rust struct 默认 snake_case，忘加 `rename_all = "camelCase"` → 字段名全错 | 任何对外序列化的 struct/enum-内部字段都加 `rename_all`（见 §3） | PORTING_MISTAKES serde naming mismatch 系列（多条） |
| 6 | **响应格式/字段遗漏** | TS 返回完整对象，含 optional 字段、`null` vs 对象的区别 | Rust 返回简化占位（`{id, type:"entry"}` stub、总是非 null、漏 optional 字段） | 逐字段对照 TS 返回类型，optional → `Option`+`skip_serializing_if`，`T \| null` → `Option<T>` | #9, #10, #11, #12, #14, #15, #16, #17, #18, #22, #23, #24 |
| 7 | **no-op / 缺失实现** | TS 方法有真实副作用 | Rust 返回 success 但没调用对应方法（占位忘了补） | 确认每个 handler 真正调用了对应 session 方法 | #6, #7, #8 |
| 8 | **缺失校验** | TS `name.trim()` 非空等校验 | Rust 直接接受任意输入 | 补齐 TS 的输入校验，返回对应错误 | #13 |
| 9 | **缺失 enum 变体** | TS union 有 N 个成员 | Rust enum 漏掉某个 variant | 逐个核对 TS union/switch 的所有分支 | #19（`ExportHtml`）、#11/#12（`null` 分支） |
| 10 | **可选链的"未定义"与"键缺失"语义不同** | `obj?.field?.[key]`：`obj` 为 undefined 与 `obj` 存在但无该 key 是两种结果（如 `getSupportedThinkingLevels` 中 xhigh/max 只在 map 显式声明时支持） | `if let Some(map) = obj.field { ... }` 把"外层为 None"和"键缺失"合并成同一条路径，None 时误放行 | 用 `obj.field.as_ref().and_then(|m| m.get(key))` 得到 `Option<&Option<V>>`，match 三种情况（外层 None / 键→null / 键→值） | pi-ai `get_supported_thinking_levels`（无 thinkingLevelMap 时 xhigh/max 被误判为支持） |
| 10 | **错误静默吞掉** | TS `.catch()` → `emitError(id, type, msg)` | Rust `.ok()` 丢弃错误，返回 `()` 或假成功 | `match`/`?` 显式传播，失败发 `rpc_error` | #26, #（compact 失败返回 `compacted:false`） |
| 11 | **多形态内容（string \| array）** | TS `content` 既可是 `string` 也可是 `(Text\|Image)[]` | Rust 只 `as_str()` 处理 string，数组形态返回 `None` | 写 helper 覆盖两种形态，数组形态过滤 `type:"text"` 块 | #68 |
| 12 | **计数/编号边界** | TS occurrence 从 1 开始、`counts` 只统计特定集合 | Rust 把不该计入的项（如 builtins）也算进计数，编号起点偏移 | 严格复刻 TS 的计数集合与编号起点，必要时 `taken` 集合去重 | #70 |
| 13 | **缺失事件发送 / 状态变更** | TS agent loop 在某分支发事件或 mutate state | Rust 该分支只更新本地变量、漏发事件/漏改 state | 逐分支核对 TS 的 emit 与 state mutation | #39（漏发 `auto_retry_end`）、#40（漏删 retry 前的 assistant 消息）、#62 |
| 14 | **硬编码常量代替运行时值** | TS `this.model?.contextWindow ?? 0` | Rust 写死 `128_000` | 取运行时值，`?? 0` → `unwrap_or(0)` | #41, #42 |
| 15 | **路径解析/规范化缺失** | TS 解析相对路径、校验 cwd | Rust 直接用原始字符串 | 复刻 path 解析与 cwd 校验 | #（session cwd 系列 #65/#67）、相对路径条目 |
| 16 | **动态类型 `any`** | TS `any`/`Record<string, any>` | Rust 一律当 `Value` 处理可能丢失结构化信息 | 标注为高风险点，能建具体类型就建，否则 `serde_json::Value` + 显式注释 | 全项目 `serde_json::Value` 用点 |
| 17 | **数据结构 in-place 语义** | TS 对象引用被原地替换，后续读取已是新值 | Rust `Vec` 替换元素后，旧引用仍指向旧对象 | 替换后**重新读取**，不要复用旧引用 | #62 |
| 18 | **缺失前置检查 / 逻辑分支** | TS 在发送前/出错时做前置检查（context overflow 检测、pre-prompt compaction、retry 前清理） | Rust 漏掉该分支，错误直达或被忽略 | 逐个对照 TS 的 if/前置 guard，补齐对应检查与处理 | #44, #45 、并行工具预检后的 abort 未跳过已入队的 future（pi-agent-core `execute_tool_calls_parallel`）、边界 `continue` 缺少 `canContinue` 守卫 + 判定公式漏 `hasQueuedMessages` 项（pi-coding-agent `build_boundary_preview`/`turn_end`） |
| 19 | **快照克隆被当作共享状态写入** | TS `this.session.model = x` 直接改共享对象 | 调用某个 `state()`/`getState()` 返回**克隆快照**（如 `Arc<RwLock<T>>` 的 `read().await.clone()`），在其上赋值/`push` 后丢弃——编译通过、行为静默丢失 | 写状态必须用真正的 setter 或 `update_state(&mut)` 写锁；任何 `let mut state = x.state().await` 后出现赋值/push 都要怀疑是克隆丢写 | #75（`set_model`/`set_thinking_level`/`set_active_tools_by_name`/`send_custom_message`/`_flush_pending_bash_messages`/`cycle_model`/`record_bash_result` 共 7 处） |
| 20 | **执行时上下文 vs 构造期快照** | TS `ExtensionRunner.createContext()` 每次 dispatch 新建 context，`ui`/`mode` 等字段是 getter，调用时实时读 runner 上可变的绑定（`bindExtensions({ uiContext })` 换绑后全部路径立即生效） | Rust 在构造期把整个上下文（含 ui/runtime）快照进长期存活的闭包 `Arc`，宿主事后换绑（如 TUI `set_extension_ui_context`）只改了另一个 context——编译通过，行为静默走旧默认值（如 `eprintln!("[pi] ...")` 打进 TUI 屏幕） | 需要"事后换绑"的字段用实时读取的委托/绑定（`RwLock` + delegating context，等价 TS getter），不要把可变绑定快照进长期存活闭包 | #93（bash session 环境变量）、#119（TUI 换绑 UI 后扩展工具 notify 仍走默认 eprintln） |
| 23 | **clone 语义不一致（部分共享、部分深拷贝）** | TS 单实例对象，`this.runtime.registerProvider(...)` 与后续 `session.model` 读的是同一份状态 | Rust 结构体手写 `Clone` 时一半字段 `Arc::clone`（共享）、一半 `RwLock::new(read().clone())`（深拷贝）：写入落到副本上，编译通过、测试若只用同实例也通过，但生产路径（扩展钩子拿到 clone、session 持有另一 clone）**静默不生效** | `Clone` 要么整体共享（可变状态一律 `Arc<RwLock<..>>`/`Arc<..>`），要么整体深拷贝并确保写入者就是持有者；引入新 clone 点时对照 `runtime.registerProvider` → session 可见性写回归测试 | extension `registerProvider` 的 `models` 对 session 不可见（PORTING_MISTAKES `register_provider` 条） |
| 24 | **多参数 API 折叠为单 payload 后参数错位** | TS `pi.registerProvider(providerId, config)` 两参：第一个是 provider id，`config.name` 是显示名 | 移植成单 `Value` payload 后沿用旧的“从 `config.name` 取 provider id”写法：provider 注册到错误的名字下（或直接丢失），且两参语义再难还原 | 定义显式 payload 结构（如 `{ providerId, config }`）并在文档注释里写清字段来源；不要复用 config 内部的同名字段充当外部参数 | extension `registerProvider` 把 `config.name` 当 provider id（同上条同一处修复） |
| 27 | **正则改手写解析时丢掉了"有界性"** | TS 用正则匹配片段（`/\[paste #(\d+)( …)?\]/`），匹配范围由正则自身界定 | 手写解析用整段字符串做"结尾/开头"判断（如 `suffix.ends_with(" chars]")`），于是只要目标片段后面还有内容就解析失败——**显示用的占位符被当成普通文本提交**（粘贴后一输入任何内容即触发） | 手写替换正则时，逐条对照正则的**匹配边界**：返回片段自身长度而不是"吃到最后"；用"片段 + 尾随文本"的用例覆盖（不能只测片段独占一行/串尾） | pi-tui `parse_paste_marker`（PORTING_MISTAKES #22） |
| 26 | **同一语义的多条实现路径只对齐一半** | TS 把该语义收敛到**唯一** helper，所有适配器/分支都调它（如工具声明一律 `getCurrentTools(context.messages)`，没有"这个分支读字段、那个分支读 transcript"的差别） | Rust 里同一语义存在两条来源（如 `context.tools` 简写 vs transcript 的 `toolsAdded`），迁移时只让其中一条分支走新路径，另一条仍读旧字段。两条分支**各自的单测都过**（夹具把旧字段填满），只有真实调用方的入参形态（如 `tools: None`）才暴露——请求照发，只是**静默少发内容**（整段 `tools` 消失），不报错、不 panic | 迁移共享语义前先枚举**所有**读取该语义的分支（含 provider 入口的折叠/非折叠两条路径），逐个改；测试必须用真实调用方的入参形态，不能用把字段预先填满的夹具 | pi-ai mid-convo 工具声明：native tool-changes 分支读了 transcript，通用分支读恒为 `None` 的 `context.tools`，25 个 mid-convo 模型请求体缺 `tools`（PORTING_MISTAKES "mid-convo 工具声明"） |
| 25 | **滚动窗口用绝对索引当行偏移** | TS `SelectList::render` 用 `lines.push(...)` 顺序输出可见窗口（窗口起点恒为组件第 0 行，天然相对） | Rust 把「条目绝对索引」直接当行号（`area.y + i`），`start > 0` 滚动后首项下移、末项越界被边界检查裁掉——编译通过、选中高亮正常，只有滚动时可见项错位/缺失 | 渲染滚动窗口时用窗口相对偏移（`i - start`）；循环变量若是绝对索引，务必与窗口起点相减，不能直接当行偏移 | pi-tui 补全菜单滚动（PORTING_MISTAKES #14） |
| 26 | **单行 `Paragraph` 裁剪 vs 组件自动换行** | TS 组件（`Text`/`Box`）按渲染宽度自动折行（`wrapTextWithAnsi`），长内容增高容器而不是被截断 | Rust 把整行塞进 `Rect { height: 1 }` 的 `Paragraph::new(line)`（无 `.wrap(...)`）→ 超宽部分被**静默裁剪**（不 panic、不换行），且高度计算也按 1 行硬编码，容器高度与内容不符 | 需要换行的标题/文本行用 `visual_lines` / `word_wrap_line_with_joiners` 折成多行逐行渲染，并让 `block_height` 用**同一** wrap 计算行数，否则滚动/布局错位 | bash/read/grep/write/edit/fallback 工具标题（长 command/路径/pattern 被裁剪，PORTING_MISTAKES #20） |

| 21 | **应用级快捷键遮蔽编辑器键位** | TS 应用级 handler 只拦截明确注册在 app 层的键（如 Ctrl+X/Ctrl+C），其余 ctrl/alt 字母落给编辑器（`tui.editor.*` 绑定：ctrl+b=left、ctrl+f=right、ctrl+a/e=行首尾…） | Rust 在 interactive 层把某个 ctrl 字母无条件映射成应用动作（如 `Ctrl+B → AbortBash`），该键永远到不了编辑器——两个方向表现不一致（Ctrl+F 能用、Ctrl+B 被吞），且原版根本没有这个应用级绑定 | 逐一核对应用级 handler 的键位是否在原版 app 层注册过；编辑器能处理的 ctrl/alt 字母不要在上层拦截 | `Ctrl+B → AbortBash`（应为编辑器 `cursorLeft`；bash 中止 = Esc），见 PORTING_MISTAKES（interactive.rs） |

| 22 | **前缀键未命中未回填** | TS 无 vim 前缀键；编辑器里普通字符一律插入 | Rust 自行加多键序列（`g`→`gg`），第一个键只置"待定"状态、不落字，后续键不匹配时直接处理后续键——序列未完成的那个字符被永久吞掉（`go` → `o`），且原版根本没有这个绑定 | 多键前缀必须缓存未完成的按键，下一键不匹配时先把它作为字面输入回填，再处理下一键；更优先的是先核对原版是否真有该键位 | `gg`/`G` 转录滚动（应为 Home/End，plain g/G 插入），见 PORTING_MISTAKES（pi-tui app.rs） |
| 27 | **符号链接被当作目录** | TS 的 fd/ignore 遍历按符号链接的目标类型处理；指向文件的链接就是文件 | Rust 目录分支写成 `path.is_dir() || path.is_symlink()`：指向**文件**的符号链接也进目录分支，对文件 `read_dir` 失败，资源被静默丢弃（只留一条 warning），行为在“真文件 vs 符号链接”下不同 | `is_dir()` 本身已跟随符号链接；目录分支只判 `is_dir()`，符号链接到文件走文件分支按扩展名加载 | #132（`.pi-rs/skills/check-docs.md -> …` 被当成目录丢弃，真实会话验证发现） |
| 28 | **子串替换当作路径/边界处理** | TS `formatCwdForFooter` 用 `resolve`+`relative` 判断“是否在 home 之内”，只缩写 home 本身及其后代；`process.env.HOME \|\| USERPROFILE` 中空串是 falsy | Rust 直接 `cwd.replace(&home, "~")`：兄弟路径（`/home/user2` + home `/home/user`）被错误缩写为 `~2`；HOME 为空串时 `replace("","~")` 在每个字符间插 `~` | 路径比较用词法 `resolve`/`relative` + 边界判定（`..` 前缀/绝对路径），不要用字符串替换；环境变量按 TS truthy 语义过滤空串并回退备用变量 | footer line 1（PORTING_MISTAKES #21） |
| 29 | **显示门控条件被省略** | TS 仅在 `getAvailableProviderCount() > 1` 时显示 `(provider)` 前缀，仅在 `cost \|\| usingSubscription` 时显示成本 + ` (sub)` | Rust 只看 `provider.is_some()` / `cost > 0`：单 provider 多显示前缀、订阅制 0 成本被省略、`(sub)` 标记丢失 | 逐条核对 TS 的显示门控条件与联合判断（`x > 0 \|\| flag`），把依赖的外部计数/标志经消息回填进 view model | footer line 2（PORTING_MISTAKES #22） |
| 30 | **本地启发式取代原版启发式** | TS 的估算/打分有明确的公式（token 估算 = 按 role 原始 UTF-16 字符数 `ceil(chars/4)`，图片 4800 字符，bash = 命令+输出，summary = summary） | Rust 自行换成“更聪明”的 CJK 加权启发式（`cjk*1.5 + non_cjk/4`、图片 100），编译通过、单测自洽，但数值系统性偏移，驱动的阈值（上下文百分比、自动压缩）随之偏移 | 移植任何启发式/估算函数时逐行对照原版公式与常量，不要用“看起来更准”的替代实现；若要改必须登记 `DEVIATIONS.md` | 上下文 token 估算（PORTING_MISTAKES pi-coding-agent #133） |

| 31 | **空内容事件被内容门控丢弃** | TS 的 `message_start`/`message_end` 是消息生命周期事件：即使 assistant 的 text/thinking 为空（连接失败、认证错误发生在首个 token 前），也创建组件并在 `message_end` 渲染 `Error: ...` | Rust 用 `if !text.is_empty() || !thinking.is_empty()` 过滤 `MessageEnd`；又只在首个 text delta 时建 TUI 行，导致空内容错误既没有行也没有终止事件 | 生命周期事件按类型转发，不以业务内容非空作为门控；在 `message_start` 建行，`message_end` 无条件终结；空内容错误必须有回归测试 | #152（pi-coding-agent assistant 错误在 TUI 消失） |

| 32 | **终态事件覆盖已流式状态** | TS provider 的 catch 分支发出累计 `output`，`message_end` 用最终消息更新组件；已流式文本、tool call、usage 保留 | Rust 部分 provider 包装层在 transport error 时合成空 `content` 或只带部分 block；agent loop / TUI 若直接覆盖终态，已显示内容与 usage 被清空 | 以 partial 为基准按 block 合并（保留顺序、追加终态缺失块、过滤空 text）、终态 usage 为空时继承 partial；TUI 不用空白终态 payload 清空已有文本；补空内容、tool-call-only、同类别前缀、顺序/usage、partial+failed-tool 回归测试 | pi-agent-core `stream_assistant_response`（PORTING_MISTAKES）、pi-coding-agent #152 |
| 33 | **`Promise.all` 被译成顺序 `await`** | `Promise.all(thunks.map(t => t()))`：所有 thunk 同 tick 启动、并发执行，完成序回传 | Rust 里 `Vec<Pin<Box<Future>>>` 逐个 `fut.await`：future 只在 `.await` 时才开始轮询，于是 **N 个操作串行**（延迟线性叠加），事件也按调用序而非完成序发出 | 收集完 future 后 `futures::future::join_all(...)`（保序回传），把"完成即发事件"的逻辑放进每个 future 内部；并发模块必须有时间断言用例（如两个 120ms 工具总耗时 < 230ms） | pi-agent-core `execute_tool_calls_parallel`（此前"并行"实为串行，2026-10-26 修复） |
| 34 | **`try { ... } catch { 降级 }` 被译成 `?` 传播** | TS 常写成"先试严格模式，不支持就降级"（`try { makeStrictJsonSchema(); return true } catch { if (strict !== "require") return undefined }`） | Rust 用 `?` 把内部转换错误直接冒泡到调用方 → 本该"静默降级"的场景变成**整个请求失败** | 逐条对照 try/catch：区分"可降级的 Unsupported 类错误"与"应传播的错误"，降级分支显式写出（`Err(_) if strict == Prefer => Ok(None)`） | pi-ai `resolve_json_schema_strict_sampling`（2026-10-26 修复） |
| 35 | **条件子句只搬了一部分** | TS 的开关常是多条件合取：`model.reasoning && thinkingEnabled && (interleavedThinking ?? true) && forceAdaptiveThinking !== true` | 直译时只搬最后一个 `!==` 子句（或只搬第一个），编译通过、单测自洽，但**非推理模型也会带该 beta/参数**，服务端行为不同 | 翻译开关时把 TS 表达式整体抄下来逐项对应，缺字段的形态（`x ?? true`）显式写默认 | pi-ai anthropic interleaved-thinking beta（2026-10-26 修复） |
| 36 | **可恢复工具失败被聚合为进程退出失败** | TS print mode 的退出码只由最终 assistant 回合决定：text 仅在最终 `stopReason` 为 `error`/`aborted` 时返回 1，json 成功跑完即返回 0；中间工具 `isError` 是可回灌给模型的结果 | Rust 监听任意 `ToolExecutionEnd.is_error` 并累积失败标志，导致一次可恢复工具失败把整个进程标成 exit 1（依赖退出码的 subagent 随之误判） | 不要把工具级 `isError` 聚合为进程级失败；text 结束看最终 assistant `stopReason`，json 仅在 prompt/执行本身失败时返回 1，工具失败继续作为事件和工具结果传递 | pi-coding-agent `print_mode`（PORTING_MISTAKES #166） |
| 37 | **数组 `filter_map` 解析必填项会静默丢任务** | TS 对 `tasks`/`chain` 数组按元素校验，必填字段非法时整次参数校验失败 | Rust `items.iter().filter_map(TaskStep::parse).collect()` 把解析失败的元素直接过滤，`tasks` 少跑、`chain` 少走，且调用仍可能被当作成功 | 解析必填数组时用逐项 `Result` 后 `collect::<Result<Vec<_>, _>>()`；任一元素失败即拒绝整个请求并报告索引，禁止用 `filter_map` 跳过必填项 | pi-extensions subagent 的 `tasks`/`chain`（2026-10-27） |
| 38 | **魔数嗅探只校验前缀，跳过结构校验** | TS 识别图片时不仅比对文件头，还解析后续字段：PNG 校验 IHDR 长度、扫描 `acTL` 拒绝 APNG，BMP 校验声明文件大小/像素偏移/DIB 头（planes、bpp） | Rust 只比对前缀（`89 50 4E 47…`、`BM`）就把文件判定为图片：APNG、只有签名的伪 PNG、任意 `BM` 开头的非 BMP 都会被当作图片送进模型 | 逐行移植 TS 的辅助校验函数（`isPng`/`isAnimatedPng`/`isBmp`/`readUint*`/`startsWithAscii`），并对越界读取用 `.get()` 返回 0 复刻 JS 的 `?? 0` 语义；不要用 `starts_with` 代替完整解析 | #173（PNG/BMP 判定过宽、APNG 未拒绝） |

| 39 | **JS `String.length` 是 UTF-16，不是 scalar/byte** | `s.length`、`slice(0, n)`、阈值判断都按 UTF-16 code unit 计数；astral 字符（emoji、部分 CJK 扩展）算 2 | Rust `chars().count()` 按 scalar、`len()` 按 UTF-8 字节，都会在 astral 字符上提前/延后触发阈值；`&s[..n]` 还可能切在字符中间 panic | 长度用 `encode_utf16().count()`（或 `pi_ai::utils::text::utf16_len`）；截断用 `truncate_utf16`（跨代理对时整字丢弃，见 DEVIATIONS #38） |
| 40 | **JS `toFixed` 与 Rust `{:.N}` 的 tie 规则不同** | `1.25.toFixed(1) === "1.3"`（精确 tie 远离零）；`1.005.toFixed(2)` 受二进制表示影响 | Rust `format!("{:.1}", 1.25)` 是 `"1.2"`（half-to-even） | 用 `pi_ai::utils::text::to_fixed` / `pi-tui::text_utils::to_fixed`（先 `(v*10^n).round()/10^n` 再格式化） |
| 41 | **gitignore 不是简单 glob** | `ignore` npm 包支持 `**`、anchored 模式、目录-only 模式、negation 顺序与父目录匹配 | 手写 `contains`/`starts_with`/`ends_with` 只覆盖 `*` 前后缀，`**`/目录/negation 会误判 | 用 `ignore` crate 的 `GitignoreBuilder` + `matched_path_or_any_parents(path, is_dir)` |
| 42 | **JS number 参数可能为小数/负数** | `limit ?? 500` 后直接参与 `results.length >= limit`；`2.5` 实际允许 3 条，`-1` 立即停止；`Array.slice` 再按 ToInteger 截断 | `as_u64()` 对小数/负数返回 `None`，静默回退默认值（例如 500），行为差异最大 | 需要时按 `as_f64()` 保留原值，比较用 f64，切片前再 `trunc()`；不能一律转 `usize` |
| 43 | **内容追加重置交互状态** | TS 里「用户交互状态」与「内容增长」解耦：ScrollView 的 `followingEnd` 只由用户滚动/`scrollToEnd` 改变，新消息或流式输出追加只更新内容，不改变跟随状态（不跟随就保持当前 `scrollTop` 锚点） | Rust 在 `push_message` 里顺手写 `auto_scroll = true`，于是流式/多消息 run 中每来一条新消息就把正在向上阅读的用户拽回底部；单测在「已在跟随」状态下验证通过，掩盖了手动滚动后的回归 | 内容追加路径不写跟随状态；只有用户动作（End / 点击跳转指示器 / 滚到底部）改变它。补「向上滚动 + 流式追加 + 新消息到达」的视口锚定测试 |

> 复核重点（CLAUDE.md）：是否引入了上表模式、生命周期/所有权是否合理、错误路径
> 是否正确传播、状态机事件顺序是否与原版一致。

---

## 6. 不逐行复刻的部分（与 CLAUDE.md / DEVIATIONS.md 一致）

- **TUI 渲染层**（`pi-tui` / `packages/tui`）：组件层不逐行复刻原版
  （Ratatui + vendored `xai-grok-markdown` 管线替代原版自研组件库，见
  DEVIATIONS.md 与 THIRD-PARTY-NOTICES.md）；**状态机语义**（有哪些状态、
  转移条件）与原版一致；原版各 selector 组件（约 17k 行 TS）待后续任务。
- **扩展系统内部实现**允许偏离原版（DEVIATIONS.md 顶部已确认偏差），但**对外
  interface 与函数行为**必须与原 TS 版本一致。
- **Node.js 特定运行时行为**（process/fs API 细节）按 Rust 生态惯用法重写，不
  追求 API 名一致，但在代码注释里注明"有意偏离原版，原因 XXX"。

阶段四对齐检查遇到这三类差异时按**已确认偏差**处理，不要在"对齐"名义下悄悄改
回去（CLAUDE.md 4.2：先查 DEVIATIONS.md，状态"已确认保留"的禁止修改）。

---

## 7. 与其他文档的关系

- `DEVIATIONS.md`（根 + 各 crate）：登记有意偏差，"已确认保留"的不可改回。
- `PORTING_MISTAKES.md`（各 crate）：每修一个真回归 bug 补一条；根因模式归到本
  文件 §5 陷阱表，新模式同步回填本表。
- `CONTRACT_ALIGNMENT.md`（各 crate）：公开 API 行为对照表，"是否一致=否"必须引
  用 `DEVIATIONS.md` 编号。
- 三个阶段工作流、模块合并检查清单见 `CLAUDE.md`，本文件不重复。

---

## 8. app-owned 文本选择子系统移植映射（TuiAltScreen 选择 → pi-tui）

原版位置：`packages/tui/src/tui-alt-screen.ts`（选择相关代码约 400 行 +
`test/tui-alt-screen.test.ts` 20 余条用例）。pi-rs 侧落在
`crates/pi-tui/src/selection.rs`（纯逻辑）+ `app.rs`（鼠标路由/高亮/命令）。

### 8.1 模块与职责

| 原版符号 | Rust 位置 | 职责 |
| -------- | --------- | ---- |
| `SelectionPoint` / `SelectionRange` | `selection::{SelPoint, SelSpace}` | 选择端点；`SelSpace` 区分转录内容行（Content）与屏幕行（Screen） |
| `SelectionGranularity` | `selection::Granularity` | `character` / `word` / `line` |
| `TERMINAL_WORD_SELECTION_JOINERS` | `selection::JOINERS` | `/`、`-` 连词 |
| `getWordSelection` / `getLineSelection` | `selection::{word_range, line_range}` | 双击/三击范围（UAX #29 word bounds + joiner 合并） |
| `getSelectionColumns` / `getActiveSelectionText` | `selection::{columns_for_row, extract_text}` | grapheme 列吸附 + 逐行裁剪、`trimEnd`、`\n` 连接 |
| `applySelectionHighlight` / `applySelection` | `app::apply_selection_highlight` | 选中单元格加 `REVERSED`（原版 `\x1b[7m`，每个 `m` 序列后重发） |
| `handleSelectionMouseEvent` | `app::handle_selection_mouse` | press/drag/release 状态机 |
| `updateSelectionAutoScroll` / `autoScrollSelection` | `app::selection_auto_scroll` | 拖到视口边缘后按 tick 滚动并延伸焦点 |
| `copyOnSelect` / `copySelection` | `Model::copy_on_select` + `Cmd::CopySelection` | 松手复制；宿主执行 system clipboard + 提示 |
| `hasActiveSelection` / `copyActiveSelectionToClipboard` | `Model::selection_text` / `Cmd::CopySelection` | `Ctrl+X` preferSelection 路径 |

### 8.2 核心数据结构映射

- 原版 `scrollView` 字段（选择点属于哪个滚动视图）→ `SelSpace`：
  `Content`（转录，行号是**内容行**，需按 `body_scroll` 投影到屏幕）与
  `Screen`（docked 区域，行号即屏幕行）。`getSelectionBounds` 中
  `anchor.scrollView !== focus.scrollView` 的判定 → `space` 不同即返回 `None`
  （跨区选择不成立）。
- 原版每帧从 `previousScreen` / `scrollContentLines` 取源文本；Rust 在 press
  时把源文本快照进选择状态（`source_lines`），drag 期间复用——等价于原版
  用"上一帧"文本的语义。
- 原版反转视频作用于渲染后的 ANSI 行；Rust 作用于 ratatui `Buffer` 单元格，
  对宽字符起始单元格设置 modifier（延续单元格 symbol 为空，不受影响）。

### 8.3 高危陷阱标注

| 模式 | 原版行为 | Rust 天真翻译的坑 | 正确做法 |
| ---- | -------- | ----------------- | -------- |
| 列越界 | JS `sliceByColumn` 越界返回空串 | `line[i]` 越界 panic | 全部经 `columns_for_row` 裁剪到 `[min,max]` |
| 宽字符/组合字 | `getGraphemeCellRange` 把端点吸附到 grapheme 边界 | 按 `char` 而非 grapheme 切列，CJK/emoji/组合音标被切半 | 用 `unicode-segmentation` grapheme + `unicode-width` 累计单元格 |
| `trimEnd` | 每行复制前 `trimEnd`，行尾空格不进剪贴板 | 直接整行拼接带出 padding | `extract_text` 逐行 `trim_end` |
| 复制排序 | 松手时先 `stopSelectionAutoScroll` 再复制 | 先复制再停 autoscroll，多滚一帧、内容与高亮不一致 | 顺序：停 autoscroll → 更新 focus → 复制 |
| 焦点丢失 | `FOCUS_OUT` 只在 `selectionPressActive` 时清空 | 无脑清空，导致已完成的选择被误清 | 仅 `press_active` 时清 anchor/focus |
| 非滚动区选择 | 屏幕点以 `previousScreen` 为源 | 用转录内容行当屏幕行，行号错位 | `SelSpace` 区分两个坐标空间 |

### 8.4 对外接口（新增）

- `terminal::InputEvent::{Mouse(MouseEvent), FocusLost}`：press/drag/release/
  move 与焦点丢失（`EnableFocusChange` = `?1004h`，对齐原版
  `ENABLE_ALL_MOTION_MOUSE` 的 1004h）。
- `app::Msg::{Mouse(MouseEvent), FocusLost, SetCopyOnSelect(bool)}`。
- `app::Cmd::CopySelection(String)`：宿主写系统剪贴板后回显成功/失败（原版
  `flash("Copied!")`，Rust 无 flash 概念，沿用 system 消息，见 DEVIATIONS）。
- `Model::{selection_text, has_active_selection, set_copy_on_select,
  selection_auto_scroll_active, selection_auto_scroll}`。
- 设置项 `fullscreenCopyOnSelect`（默认 `true`）：
  `SettingsManager::{get,set}_fullscreen_copy_on_select` +
  `AgentSession::{get,set}_fullscreen_copy_on_select` +
  interactive 启动时写入模型。

## 9. 搜索类工具（grep / find）外部二进制映射

原版 `packages/coding-agent/src/core/tools/{grep,find}.ts` 不自己实现搜索，而是
spawn 外部二进制；`utils/tools-manager.ts` 负责解析/下载。Rust 侧一一对应：

### 9.1 模块对照

| TS | Rust | 说明 |
| -- | ---- | ---- |
| `createGrepToolDefinition` + `spawn(rg, args)` | `core/tools/grep.rs` | `rg --json` 事件流 → 匹配收集 → 退出后格式化（context 需读文件，故延后） |
| `createFindToolDefinition` + `spawn(fd, args)` | `core/tools/find.rs` | `fd` 逐行输出 → 相对化 → 截断 |
| `ensureTool("rg"\|"fd")` / `getToolPath` + `ToolStatus` | `utils/tools_manager.rs` | 本地 bin 目录 → PATH → GitHub release 下载；`ensure_tool_async`/`ensure_tool_with_status_async` 用 `spawn_blocking` 包住（内部是 curl/tar 子进程） |
| 交互模式启动预热（`interactive-mode.ts:1076`） | `modes/interactive.rs`（启动时两个后台任务） | 状态文案与 TS `showManagedToolStatus` 一致（info 原样、warning 加 `Warning: ` 前缀），以 system 消息进转录；Rust 不 await（不阻塞启动） |
| `relativizeFindResultPath` | `find::relativize_find_result_path` | 绝对路径相对化 + posix 分隔符 + 保留尾斜杠 |
| `formatPath`（grep 内部函数） | `grep::format_path` | 目录搜索时相对搜索根（`..` 开头则退回 basename），文件搜索取 basename |
| `truncateHead(x, { maxLines: MAX_SAFE_INTEGER })` | `truncate::truncate_head_bytes_only` | 只按字节截断，行数不设限（行数已由命中上限控制） |
| `formatSize(DEFAULT_MAX_BYTES)` | `truncate::format_size` | 注意 `DEFAULT_MAX_BYTES` 是 **50KB**，不是 256KB |

### 9.2 参数对齐（改动时逐字核对）

- grep：`--json --line-number --color=never --hidden` + 可选 `--ignore-case` /
  `--fixed-strings` / `--glob <G>` + `-- <pattern> <path>`；`limit` 先 `max(1)`。
- find：`--glob --color=never --hidden` +（不在 git repo 内时）`--no-require-git`
  + `--max-results <N>` +（pattern 含 `/` 时）`--full-path` 且补 `**/` 前缀
  + `-- <pattern> <path>`。

### 9.3 高危陷阱

| 模式 | 原版行为 | Rust 天真翻译的坑 | 正确做法 |
| ---- | -------- | ----------------- | -------- |
| `.gitignore` 生效条件 | rg 默认 `require_git`：**只有 git repo 内**才应用 `.gitignore`；fd 用 `--no-require-git` 在 repo 外也应用 | 以为"两者都尊重 gitignore"，在非 repo 目录写测试断言 grep 忽略文件 → 断言失效 | 测试里先建 `.git/` 目录再断言 grep 忽略；fd 侧不需要（`--no-require-git`） |
| 路径格式 | 目录搜索输出相对搜索根的路径（`sub/a.txt:1:`），文件搜索输出 basename | 一律输出 basename，或输出绝对路径 | 走 `format_path` 三分支：相对 / `..` 越界退回 basename / 文件取 basename |
| 上下文块 | context>0 时逐匹配输出 `path:line:` 与 `path-line-`，**无** `--` 分隔行 | 沿用 grep CLI 习惯插入 `--` 分隔 | 只输出标记行，不加分隔 |
| 命中上限语义 | `matchCount >= effectiveLimit` 即 `matchLimitReached = true` 并 kill 子进程（正好等于上限也算） | 只有遇见第 N+1 个命中才置位 | 收满即置位并 kill |
| 退出码 | rg：0 有命中 / 1 无命中 / 2 出错；fd：0 成功，非 0 且无输出才报错 | 把 1 当成错误，或把"有输出但退出码非 0"直接当成功 | 按上表分支；错误信息优先用 stderr |
| 工具错误 | TS `reject(new Error(...))` | Rust 返回 `Ok(文本)` 会被当成正常输出 | 返回 `Err(...)`（agent loop 会转成 `is_error` 工具结果） |
| 二进制解析顺序 | 先解析已有二进制，再判离线；`PI_OFFLINE` 接受 `1/true/yes` | 先判离线再解析 → 离线时明明装了 rg 也用不了 | 顺序：本地 bin 目录 → PATH → 离线拦截 → 下载 |

### 9.4 工具错误语义（read / write / edit / bash）

TS 的工具失败一律 throw/reject，由 agent loop 转成 `isError` 工具结果；Rust 侧
对应 `Err(...)`（`agent_loop.rs` 的 `create_error_tool_result`）。两条约定：

- **不要**把错误包成 `Ok(AgentToolResult { text: "Error …" })`——模型会当成成功输出。
- "带结果的错误"（例如扩展 `ToolCallOutput.is_error`）返回
  `Err(ToolExecutionError::new(result, message))`；agent loop 会原样保留
  `result` 的 `content`/`details`/`usage`/`terminate`，并把工具结果标为
  `is_error=true`。普通 `Err` 仍会生成不带结构化结果的通用错误。
