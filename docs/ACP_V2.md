# ACP v2 支持说明（preview）

> 参考规范：<https://agentclientprotocol.com/protocol/v2/migration>、
> <https://agentclientprotocol.com/protocol/v2/schema>、Rust SDK v2 指南
> <https://agentclientprotocol.github.io/rust-sdk/protocol-v2.html>
> 代码位置：`crates/pi-coding-agent/src/modes/acp/v2/`

## 1. 为什么是"自带 front-end"而不是升级 SDK

`Cargo.toml` 里固定的 `agent-client-protocol = 0.10.4` 只实现协议 v1
（`ProtocolVersion::LATEST == V1`，schema 0.11.4 没有 v2 类型）。上游从
**0.13 起**引入 `unstable_protocol_v2`，但那已经是 SDK 的第二次重写
（`AgentSideConnection` + `trait Agent` 的模型被 `Agent.v1().connect_with(...)`
+ 事件处理器模型取代），整体迁移约等于重写 6.6k 行的 ACP 层。

因此这里采取**双栈 + 薄适配器**方案（协议文档本身推荐的做法：*keep two thin
protocol layers behind shared application logic*）：

```
stdin ──► 读第一帧 initialize
          │
          ├─ protocolVersion >= 2 ──► v2 前段（本目录，自写 JSON-RPC）
          └─ 否则 ─────────────────► v1（上游 SDK，原有代码零改动）
```

两条路径共用同一套会话层（`SessionRegistry` / `SessionCommand` /
`SessionTask` / `EventTranslator`），也就是同一份 pi 会话、同样的工具执行、
同样的 slash command。

代价：v2 的 wire 类型在本仓库手写（`v2/wire.rs` + `v2/project.rs`）。
收益：v1 行为完全不变（v1 的 ACP 测试全部保持通过），v2 可以立刻给客户端用，
依赖树不动。

## 2. 版本协商

* `modes/acp/mod.rs::peek_protocol_version` 只读第一帧的
  `params.protocolVersion`：
  * `>= 2` → v2；否则（含解析失败、缺字段）→ v1，保持 SDK 原本的
    fallback-to-latest 行为。
  * 已读走的这一行通过 `PrefixedReader` 原样回灌给选中的实现，客户端无感。
* v2 侧仍然完整实现初始化状态机：
  * 未 `initialize` 前收到其他请求 → `-32600`；
  * `initialize` 可重复（在第一个非 `initialize` 请求之前），之后再来 → `-32600`；
  * `protocolVersion < 2` → `-32022`，`data: { requested, supported: [2] }`；
  * `id: null` 的请求 → `-32600`；JSON-RPC batch（数组）→ `-32600`；
  * 非法 JSON → `-32700`。

## 3. 已实现的 v2 接口

| 方法 | 说明 |
| --- | --- |
| `initialize` | 返回 `protocolVersion: 2`、必需的 `info`、对象式 `capabilities`、空 `authMethods` |
| `session/new` | 校验绝对 `cwd`、解析 v2 `mcpServers`（要求 `type`，`stdio.command` 必须绝对路径，名字唯一，拒绝 SSE），返回 `sessionId` + `configOptions` + `availableCommands` |
| `session/list` | 支持 `cwd` 精确过滤（省略=不过滤）、`cursor` 分页（非法 cursor → `-32602`）、按最近活动倒序 |
| `session/resume` | 支持 `replayFrom: {type:"start"}`；回放顺序 = 历史 → `replay_complete` → 当前 `state_update(idle)` → 响应；不支持的 cursor → `-32602` |
| `session/close` | 幂等；先取消前台工作并等其收尾（≤2s），保证最终更新与 `idle(cancelled)` 先于响应；只摘除内存句柄，历史仍可 resume；关闭后不再发该会话的通知 |
| `session/delete` | 先取消进行中的工作，再删除会话文件（`capabilities.session.delete` 已声明），幂等 |
| `session/prompt` | 立即返回 `{ messageId }`；同时/随后发 `user_message` + `state_update(running)`；结束发 `idle` + `stopReason`，失败发 `stopReason: "error"` + `error` 对象 |
| `session/cancel`（通知） | 转发给会话层；完成通过 `idle(cancelled)` 上报 |
| `session/set_config_option` | `configId` + 必需 `type`（`id`），支持 `model` / `thought_level`（兼容 `thinking_level`）；返回完整 `configOptions` 并发 `config_option_update` |
| `session/set_mode`、`session/load` | v2 已移除 → `-32601` |
| `auth/login`、`auth/logout` | 未声明 authMethods → `-32601` |
| `tool_call/cancel`、`terminal/cancel` | 从不声明 `capabilities.cancel` → `-32602` |
| 未知 session | `-32002` + `data.sessionId` |

## 4. v1 → v2 更新投影

会话层仍产出 v1 `SessionUpdate`，`v2/project.rs` 逐条投影：

| v1 | v2 |
| --- | --- |
| `agent_message_chunk` / `agent_thought_chunk` / `user_message_chunk` | 同名 + 必需的 `messageId`（agent 侧按"每条消息一个 ID"生成，遇到 tool call 或新 turn 换新 ID） |
| `tool_call` | `tool_call_update`（首次出现即创建） |
| `tool_call_update` | `tool_call_update`（保留 v1 的"仅携带变更字段"语义，天然符合 v2 三态 patch） |
| `_meta.terminal_info` / `terminal_output` / `terminal_exit`（bash） | `terminal_update`（`command`/`cwd`）+ base64 的 `terminal_output_chunk` + `terminal_update.exitStatus` |
| `plan` | `plan_update`（`type: "items"`，`planId` 稳定） |
| `available_commands_update` | 同名 + `type: "command"` / `input.type: "text"` 判别字段 |
| `config_option_update` | 同名，`id → configId`、`group → groupId` |
| `session_info_update` | 同名 |
| `current_mode_update` | 丢弃（v2 已移除，模式走 config option） |
| `usage_update` | 未启用（feature 关闭） |

回放（`session/resume` + `replayFrom`）期间，每个按 chunk 回放的实体先发一条
空内容 primer（`agent_message` / `agent_thought` 且 `content: []`），符合
"Schema 1.19：从头发送回放必须先清空 chunked 字段"的要求。顺序由会话层的
"通知 ack"保证：`replay_history()` 每条通知都等待 ack，v2 的转发任务在把帧
投递进写队列后才 ack，因此 `replay_complete` 一定排在历史之后。

## 5. 有意保留的差异 / 未实现项

| 项 | 现状 | 说明 |
| --- | --- | --- |
| 请求插入语义 | `session/prompt` 一律立即受理并返回 `messageId`，即使有前台 turn 在跑（会话层会把 prompt 排队） | 会话层的 actor 模型保证按序插入；但规范允许"先 hold、响应保持 pending"，此处选择"总是立即受理"，与 v1 的排队行为对齐。已知差异：排队中的 prompt 被 cancel 时，v1 请求会以 `-32800` 失败；v2 侧因为已经回了成功，只能用 `idle(cancelled)` 收尾。 |
| `idempotencyKey` | 未实现（不记录、不比对） | 规范的 MUST：需要跨重连记录 key。当前 client 重试会重复插入。 |
| diff 内容 | `type: "diff"` 只给 `changes`（`operation` + 绝对 `path`），**不带 `patch`** | pi 的 edit 工具输入只有 old/new 片段，没有可靠行号，构造 `git_patch` 会与 `changes` 不一致；按规范"可在无法生成时省略 patch，客户端必须处理无 patch 的 diff"。 |
| `session/prompt` 内容类型 | 只要 `text` / `resource_link` / `image` / `resource`（`embeddedContext`）；`audio` 与其他类型 → `-32602` | 与声明的 capability 一致。 |
| `session/request_permission` | 不下发（与 v1 相同：ACP 模式没有权限通道） | 因此 `requires_action` 状态不会出现。 |
| `elicitation/*` | 未声明 `elicitation` capability，不发起 | — |
| `terminal/*` 执行类方法 | v2 已移除；只发"展示型"终端（`terminal_update` / `terminal_output_chunk`） | — |
| `subagent_update` / `session_message` | 未发：subagent 扩展在 ACP 会话内不暴露为子会话 | 属可选特性。 |
| `notice` / `compaction_update` / `usage_update` / `session_info_update`(标题) | 未发或仅透传 v1 已有的 `_meta` | 需要会话层新增事件源。 |
| `session/list` 的 `additionalDirectories`、`systemPrompt` | 接收但忽略（不声明对应 capability） | 规范允许不声明即忽略。 |

## 6. 测试

```
cargo test -p pi-coding-agent --lib modes::acp        # 全部 ACP 测试（含 v2）
```

* `v2/wire.rs`：参数解析（内容块、MCP server、cursor）、`configId`/`groupId`、
  command 判别字段。
* `v2/project.rs`：messageId 生成与轮换、tool_call upsert、bash `_meta` →
  terminal 更新、plan/config 改写、`current_mode_update` 丢弃。
* `v2/tests.rs`：声明式端到端（内存管道跑真实 JSON-RPC）——初始化协商、
  v1 请求被拒、未初始化请求、`session/new` 返回 setup 状态、`session/list`、
  `set_config_option`、未知 session / 幂等 close、非法内容块、`resume` 回放
  顺序、错误码。
* `modes/acp/mod.rs`：`peek_protocol_version` 与"同一连接按版本路由到不同
  front-end"的端到端测试（v1 / v2 各发一次 `initialize` 并校验响应形状）。

## 7. 客户端如何启用

客户端在 `initialize` 里发 `"protocolVersion": 2` 即自动走 v2；发 `1`（或不发）
仍走 v1，行为与之前完全一致。Zed 等客户端目前默认请求 v1，可在其
ACP 客户端设置里开启 v2（preview）。
