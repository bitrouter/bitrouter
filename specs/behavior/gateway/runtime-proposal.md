# Runtime 契约设计提案

> **设计提案，尚未实现。** 本文描述拟议的 `bitrouter-runtime` 契约，供 review 使用。
> 已发布的行为仍由 [gateway 行为](README.md) 和 [协议 codec](protocol-codecs.md) 定义。
> 设计基线：`b92083a`（2027-01-01）。fxEngine 参照版本：
> [`vercel-labs/fx@0944b04`](https://github.com/vercel-labs/fx/tree/0944b0497c39e7d66e7f6f115d3d68b4cbb3054d)。

## 1. 已确定的目标与待决定的范围

用户已经确定：

- **BRO 整体退役。** 不只是替换它的循环，应用本身废除。
- **服务端循环抽成独立的 `bitrouter-runtime` crate。** 它取代网关内部的 server tool loop。
- **功能集以 fxEngine 为准。** 支持 fxEngine 的全部对话控制功能，移除现有循环里 fxEngine 不支持的功能。
- **两个目标消费者。** 在网关服务端实现 OpenAI Multi-agent 和 Anthropic Message threads。

本文中“fxEngine 的功能”指它的对话控制语义：turn、事件流、工具排序、steer、follow-up、取消、yield、journal、恢复和 checkpoint。
不包括它捆绑的 provider 传输、登录、模型目录、图片缩放和标题生成，这些在 BitRouter 属于 pipeline。

以下是本文的**建议**，还不是已采纳的决定：

- 增加一项 fxEngine 没有的能力：模型调用了 runtime 不拥有的工具时，turn 以 `tool_calls` 结束（见 [R1](#11-review-决策清单)）。
- 对话记录和事件使用 `bitrouter-ai` 的类型，原样保留 provider 内容，而不是 fxEngine 的有损语义事件。
- 对话可以从调用方重放的历史构造，而不只能从 runtime 自己的存档恢复。
- fxEngine 功能集是上限；每项功能随它的第一个消费者落地，仓库不保留没有调用方的代码。

具体 review 项见 [第 11 节](#11-review-决策清单)。

## 2. 当前实现与差距

| 当前事实 | 需要改变的行为 |
| --- | --- |
| [非流式控制器](../../../apps/bitrouter/src/gateway/pipeline/server_tools/loop_controller.rs)和[流式拼接器](../../../apps/bitrouter/src/gateway/pipeline/server_tools/stream.rs)各自实现一遍循环 | 只有一个 engine；非流式结果由收集同一条事件流得到 |
| 循环随请求结束，没有日志，不能恢复 | 可选的 journal；另一个进程可以继续同一个 turn |
| 一轮里只要出现调用方工具，[整轮交还](../../../apps/bitrouter/src/gateway/pipeline/server_tools/classify.rs)，路由自有的调用也不执行 | 自有调用照常执行；调用方的调用保持未决，turn 以 `tool_calls` 结束 |
| 工具顺序执行，状态按轮聚合 | 按 `idempotent` 和 `writes` 排序和并行；每个调用有自己的结果 |
| [审批接缝](../../../apps/bitrouter/src/gateway/pipeline/server_tools/approval.rs)只有全部放行一种实现 | 删除接缝；授权在工具内部完成 |
| [上限](../../../apps/bitrouter/src/gateway/pipeline/server_tools/config.rs)：10 轮、每个工具 30 秒、总预算 120 秒、连续 3 轮错误 | 只保留模型步数上限；其余由取消、yield 或工具自身负责 |
| advisor、subagent、fusion 通过[嵌套补全](../../../apps/bitrouter/src/gateway/pipeline/server_tools/nested.rs)各做一次模型调用 | 仍是宿主工具；需要多步时在工具内部开一个子 engine |
| [入口](../../../apps/bitrouter/src/gateway/http.rs)拒绝 `multi_agent.enabled`；没有 `thread` | 由 runtime 之上的网关层实现，见[第 8 节](#8-目标-api-的映射) |
| BRO 用[检查点状态机](../../../apps/bro/src/checkpoint.rs)和 [runner](../../../apps/bro/src/runner.rs)自己实现持久循环 | 随 BRO 退役；“意图先于副作用”的语义由 journal 承担 |

## 3. 外部语义基线

### 3.1 fxEngine

`createFxEngine()` 是 libfx 最底层的对象：一个进程内存里的一段对话，没有队列，没有会话存储。
会话、排队和跨进程接力由它上面的 `createFxAgent()` 负责。
参照 [libfx 说明](https://github.com/vercel-labs/fx/blob/0944b0497c39e7d66e7f6f115d3d68b4cbb3054d/sdk/README.md#without-sessions)、[类型声明](https://github.com/vercel-labs/fx/blob/0944b0497c39e7d66e7f6f115d3d68b4cbb3054d/sdk/types/libfx.d.cts)和 [journal 格式](https://github.com/vercel-labs/fx/blob/0944b0497c39e7d66e7f6f115d3d68b4cbb3054d/src/core/agent/runtime/journal.zig)。

- `prompt()` 开始一个 turn，同一时刻只有一个。`followUp()` 排队一个后续 turn。
- turn 是一条事件流加一个结果。它提供 `cancel()`、`steer()`、`withdraw()` 和 `yield()`。
- 工具由宿主提供。每个工具声明 `idempotent`（崩溃后能否重跑）和 `writes`（能否与其它调用重叠）。
- `persistence` 是一个很窄的存储接口：`load()`、`append()` 和可选的 `saveCheckpoint()`。存储不解析内容。
- 每个状态变化先写日志再产生副作用。`resume()` 从日志折叠出状态并继续。
- `checkpoint()` 在没有 turn 运行时导出整段对话。
- 用 `createFxEngine()` 创建的对话不提供 subagent 工具。多 agent 由宿主在工具里组合多个 engine。

### 3.2 OpenAI Multi-agent

来源：[Multi-agent 指南](https://developers.openai.com/api/docs/guides/responses-multi-agent)（beta，item 结构可能变化）。

- 请求用 `multi_agent.enabled` 开启，`max_concurrent_subagents` 默认 3，限制整棵树里同时活跃的 subagent turn。
- 根 agent 名为 `/root`，子 agent 用层级路径，例如 `/root/reviewer/tester`。树的深度和总数没有固定上限。
- 六个托管动作由服务端执行，调用方不执行也不回传结果：

  | 动作 | 用途 |
  | --- | --- |
  | `spawn_agent` | 创建 subagent 并指派初始任务；`fork_turns` 决定带多少上下文 |
  | `send_message` | 给已有 agent 排队一条消息，不开始新 turn |
  | `followup_task` | 给已有的非根 agent 指派更多工作，开始或恢复它的 turn |
  | `wait_agent` | 等待调用者邮箱里的更新 |
  | `interrupt_agent` | 打断另一个 agent 的活跃 turn，不删除它的上下文 |
  | `list_agents` | 返回当前的 agent 树、状态和每个 agent 最近的任务消息 |

- 树里任何 agent 都可以发出调用方定义的 `function_call`。所有 agent 共用请求配置的工具。
- HTTP：所有活跃 agent 都结束或停在等待调用方工具时，响应完成。调用方执行工具后在新请求里提交结果。官方示例使用 `store: false` 并重放完整历史。
- WebSocket：调用方用 `response.inject` 把单个工具结果注入进行中的响应，等待的 agent 立即继续，其它 agent 不受影响。
- 输出新增 `multi_agent_call`、`multi_agent_call_output` 和 `agent_message`（内容加密）。每个 item 带 `agent.agent_name`。
- 开启后自动压缩隐式生效，根 agent 和每个 subagent 各自独立压缩。`reasoning.summary`、`max_tool_calls` 和 `/responses/compact` 不支持。

### 3.3 Anthropic Message threads

来源：[Message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)（beta）。

- 创建请求带 `"thread": {"type": "create"}` 和完整对话、`system`、`tools`。服务端把对话连同回复存在响应 `id` 下。
- 继续请求带 `{"type": "continue", "previous_message_id": …}`，只发送新消息，不发送 `system` 和 `tools`。
- thread 只能追加。每个响应 `id` 只能被继续一次，并且必须从最新的 `id` 继续。
- `model`、`tool_choice`、`thinking` 等字段在整个 thread 内固定；不一致返回 `thread_fingerprint_mismatch`。
- 调用方工具的结果作为下一个继续请求里的 `tool_result` 发送。服务端自己不运行循环。
- `stop_reason: "pause_turn"` 的响应用空的 `messages` 继续。
- thread 是尽力而为的短期状态：按 5 分钟规划，最长 1 小时，只在内存里。调用方始终保留完整对话。
- 不能继续时返回 404 `thread_not_found`，调用方用完整对话重新创建。
- 这些错误在模型运行之前返回，不消耗 token：`thread_already_continued`、`thread_continue_in_flight`、`thread_fingerprint_mismatch`、`thread_unsupported_request`。

## 4. 分层与所有权

runtime 拥有：

- 对话状态机，turn 和 step 的顺序；
- 工具批次的排序和并行；
- journal 记录的格式、折叠规则和恢复规则；
- 已接受输入（steer、follow-up）的队列。

网关拥有：

- `Model` 的实现：pipeline、fallback、计量和结算；
- 工具的实现和授权：MCP、web search、web fetch、advisor、subagent、fusion；
- journal 的存储后端、过期时间和并发租约；
- agent 树：命名、邮箱、并发上限和六个托管动作；
- 线协议渲染、固定字段的指纹校验、鉴权和租户边界。

runtime 只依赖 `bitrouter-ai` 的类型和异步基础库。它不依赖 HTTP、数据库、配置或任何网关模块。

## 5. 契约

### 5.1 术语

- **对话（conversation）**：一个 engine 持有的有序消息记录，加上指令、工具声明和模型设置。
- **turn**：一次输入以及 engine 为回答它所做的全部事情，直到以一个停止原因结束。
- **step**：turn 里的一次模型请求，加上它产生的工具批次。
- **execution ID**：一次工具调用的标识，取模型给出的调用 ID。调用重跑时保持不变。
- **head**：journal 最后一条记录的游标。

### 5.2 Engine

| 操作 | 语义 |
| --- | --- |
| `open` | 用模型、工具、指令和上限创建 engine。存储二选一：一个 journal，或一个起始 checkpoint；也可以都不给。有 journal 时先 `load` 再折叠出状态。 |
| `prompt(input, options)` | 开始一个 turn。同一时刻只有一个 turn 运行。`turn_id` 由调用方给出时，用同一个 ID 重试会继续或回答原来的 turn，不会开始第二个。 |
| `resume(options)` | 继续上一个进程留下的开放 turn，或开始下一个排队的 follow-up。没有可做的事时返回空。 |
| `follow_up(input)` | 排队一个输入，在当前 turn 结束后作为独立的 turn 运行；没有 turn 运行时立即开始。 |
| `checkpoint()` | 没有 turn 运行时，导出整段对话。 |
| `close()` | 停止接受操作并释放资源。 |

输入是一条或多条消息。它可以是用户内容，也可以是回答上一个 turn 未决调用的工具结果。
runtime 不替 provider 校验对话是否合法，例如工具结果是否与调用一一对应；它只保证自己写入的记录自洽。

### 5.3 Turn

- turn 是单消费者的事件流，加一个在 turn 结束后可读的结果：停止原因、累计用量和最后一次 provider 终止原因。
- 丢弃事件流等于取消这个 turn。
- `cancel()` 停止 turn。有 journal 时，取消先于 turn 的结束写入日志；之后任何进程加载到这个开放的 turn 都把它结束为 `cancelled`，不再继续。
- `cancel(handoff)` 不再写入任何记录，让下一个进程继续这个 turn。需要 journal。
- `steer(input, id)` 把引导内容放到这个 turn 的下一次模型请求里。工具运行期间到达的 steer 等工具结束。同一个 turn 里每个 `id` 只能用一次。turn 先结束时，steer 失败，模型没有看到它。
- `withdraw(id)` 在模型看到之前撤回一个 steer。
- `yield()` 在下一个安全点停止 turn：第一次之后的某次模型请求之前。turn 以 `yielded` 结束并保持开放，`resume` 继续它时不告诉模型发生过中断。需要 journal。

### 5.4 事件

| 事件 | 内容 |
| --- | --- |
| `model` | 当前 step 的一个 provider 流片段，按到达顺序原样转发 |
| `tool_start` | runtime 拥有的一次调用开始：execution ID、工具名、输入 |
| `tool_end` | 这次调用结束：输出，以及它是否是错误 |
| `input` | 一个 steer 进入 turn，随它所在的模型请求出现 |
| `usage` | 每个 step 结束后的累计用量 |

runtime 拥有的调用，其参数片段和边界不转发，由 `tool_start` 和 `tool_end` 代替。
调用方工具的调用片段原样转发。每个 step 自己的终止片段不转发；turn 的结果给出唯一的终止。
runtime 从不重排转发的片段。

### 5.5 停止原因

| 停止原因 | 含义 |
| --- | --- |
| `end_turn` | 模型的 step 以终止结束，runtime 没有剩余的工作 |
| `tool_calls` | 模型调用了 runtime 不拥有的工具；这些调用未决，等调用方回答（[R1](#11-review-决策清单)） |
| `max_output_tokens` | provider 报告输出达到上限 |
| `max_model_turns` | turn 达到模型步数上限 |
| `refused` | provider 报告拒绝或内容过滤 |
| `cancelled` | turn 被取消 |
| `yielded` | turn 在安全点停止并保持开放 |

结果同时原样保留最后一个 step 的 provider 终止原因，包括 runtime 不解释的原生值，例如 `pause_turn`。
只有 provider 以完整的 `stop` 或 `tool_calls` 终止的 step 才会执行工具。被截断的调用即使参数是合法 JSON 也不执行。
模型请求失败、journal 写入失败和崩溃循环让 turn 以错误结束，而不是以停止原因结束。

### 5.6 Model 接缝

`Model` 接受完整的提示（指令、工具声明、消息）和取消信号，返回一条 provider 流。
一次调用对应一个 step。路由、fallback、重试、计量和结算都在实现内部，runtime 只累加它报告的用量。
provider 自己执行的工具（例如原生 web search）随流原样通过，runtime 不拦截。

### 5.7 工具

- 每个工具声明名称、描述、输入 schema、`idempotent` 和 `writes`。`idempotent` 必须显式给出；`writes` 缺省为 `idempotent` 的反面。
- 工具集在 `open` 时固定。它的 schema 哈希记入 checkpoint 的元数据。
- 调用的上下文包含取消信号、execution ID、对话 ID 和宿主传入的上下文。
- 工具失败作为错误结果交给模型，不让 turn 失败。
- runtime 只排序，不授权。校验输入和授权动作是工具自己的事；拒绝也是一个错误结果。
- 一次模型响应里的调用按这个规则排序：`idempotent` 且不 `writes` 的调用并行执行，有上限；其余调用单独执行，等它前面的调用全部结束。
- `idempotent` 且不 `writes` 的调用可以在记录写入的同时开始。其余调用只在它的意图记录持久化之后开始，所以它的 execution ID 不会改变。

### 5.8 Journal

存储接口有三个操作，存储不解析记录内容：

| 操作 | 义务 |
| --- | --- |
| `load()` | 返回最新的 checkpoint（如果有）、它之后的记录（从旧到新）和 head。空对话返回空。 |
| `append(expected, idempotency_key, record, barrier, marks)` | 存一条记录并返回它的游标。`expected` 不是当前 head 时必须以 fenced 错误拒绝。相同的 `idempotency_key` 重试返回原来的游标。 |
| `save_checkpoint(through, data)` | 可选。存一个覆盖到 `through` 为止的 checkpoint。 |

- engine 同一时刻只发出一个 `append`。在途期间发生的变化合并进下一条记录。
- 存储可以在 `barrier` 为假的记录持久化之前确认它，前提是保持顺序；确认一条 `barrier` 为真的记录，意味着它和它之前的全部记录都已持久化。
- `marks` 告诉存储 turn 的开始、结束、yield 和被接受的输入，让存储不读记录就能跟踪 turn。
- 被 fenced 的 engine 立即停止：不再发模型请求，不再启动工具。

以下记录必须是 barrier：

1. 一个进程为某个 turn 写的第一条记录（开始或继续），先于它的任何模型请求和工具；
2. 包含非 `idempotent` 或 `writes` 调用的意图记录，先于这些调用开始；
3. 确认一个输入被接受的记录，先于向调用方确认；
4. 结束 turn 的记录（提交、取消、yield），先于结果可读。

记录集合对应 fxEngine 的 journal；名称和 JSON 形状在实现时由 schema 固定：

| 记录 | 写入时机 |
| --- | --- |
| `input_accepted` | 收到 prompt、steer 或 follow-up，在模型看到它之前 |
| `input_withdrawn` | 一个 steer 在被放入模型请求之前撤回 |
| `turn_progress` | 每次模型请求之前：turn 至今的内容、这次请求首次携带的输入、目标模型 |
| `tool_intent` | 一个批次的调用开始之前 |
| `tool_result` | 批次里一个调用结束，带模型将看到的内容 |
| `turn_committed` | turn 结束，作为一条历史 |
| `turn_yielded` | turn 在安全点停止 |
| `turn_resumed` | 崩溃的 turn 被继续，带累计的崩溃次数，先于任何重跑或请求 |
| `turn_cancelling` | 宿主取消了开放的 turn，先于 turn 的结束 |
| `history_replaced` | 压缩之后的完整历史 |

每条记录带序号和所属 turn 的序号。序号从 1 开始，没有空洞。
记录是持久化格式，跨版本读取。读取方遇到不支持的版本时拒绝整个 journal，不跳过单条记录（[R8](#11-review-决策清单)）。

### 5.9 恢复

`resume` 按折叠出的状态决定下一步。它从不猜测一个副作用是否发生过。

| 折叠出的状态 | `resume` 的行为 |
| --- | --- |
| 没有开放的 turn，有排队的 follow-up | 开始它 |
| 没有开放的 turn，没有排队的输入 | 返回空 |
| 开放的 turn 记录了取消 | 把 turn 结束为 `cancelled`；不发模型请求，不运行工具 |
| 开放的 turn 已 yield 或被 handoff | 继续，不告诉模型发生过中断 |
| 最终回复已存储，turn 的结束未存储 | 用这个回复结束 turn，不再请求模型 |
| 模型请求在途时进程停止 | 先写 `turn_resumed`，再重新请求，并告诉模型 turn 被中断过 |
| 调用有意图没有结果，工具 `idempotent` | 用同一个 execution ID 重跑 |
| 调用有意图没有结果，工具不 `idempotent` | 询问宿主的 `on_ambiguous`；宿主不要求重跑时，模型得到一个错误结果，说明调用可能已部分执行 |
| 调用已有结果 | 保留结果，不重跑 |
| 同一个 turn 已崩溃三次 | 不继续：不发请求，不运行工具，turn 以 `crash_loop` 错误结束 |

yield 和 handoff 不计为崩溃。

### 5.10 Checkpoint

- checkpoint 是带版本、有大小上限的整段对话，只在没有 turn 运行时导出。
- 它记录 runtime 版本、工具 schema 哈希和模型。加载时发现不一致，runtime 报告差异并照常加载；是否拒绝由宿主决定。
- checkpoint 可以从一组消息构造（[R2](#11-review-决策清单)）。无状态请求每次用调用方重放的历史开一个 engine，运行一个 turn，然后丢弃。
- journal 和起始 checkpoint 不能同时给出。

### 5.11 观测

runtime 通过一个宿主提供的回调报告语义事件：turn、模型调用、工具调用的开始和结束。
回调抛出的错误不让 agent 的工作失败或重试。观测是尽力而为的，不是持久的追踪记录。
网关把这些事件映射到自己的 span；runtime 不依赖任何追踪库。

## 6. 与 fxEngine 的对照

| fxEngine | 本契约 | 第一个消费者 |
| --- | --- | --- |
| `prompt`、事件流、`result` | 采纳；事件原样透传 provider 片段 | 取代现有 server tool loop |
| 宿主工具、`idempotent`、`writes`、并行批次 | 采纳 | 取代现有 server tool loop |
| provider 执行的工具 | 采纳，随流通过 | 取代现有 server tool loop |
| 步数上限，`max_model_turns` | 采纳，作为配置项 | 取代现有 server tool loop |
| 丢弃事件流即取消 | 采纳 | 取代现有 server tool loop |
| `persistence`：`load`、`append`、`expected`、`barrier`、`marks` | 采纳 | Message threads |
| `turnId` 幂等重试 | 采纳 | Message threads |
| `resume`、`onAmbiguous`、崩溃循环保护 | 采纳 | Message threads |
| `yield()` | 采纳 | Message threads（`pause_turn`） |
| 写入日志的取消 | 采纳 | Message threads |
| checkpoint 元数据不一致的报告 | 采纳 | Message threads（指纹） |
| `followUp` | 采纳 | Multi-agent（`followup_task`） |
| `steer` | 采纳，见 [R5](#11-review-决策清单) | Multi-agent（`send_message`） |
| `cancel()` 作为打断 | 采纳 | Multi-agent（`interrupt_agent`） |
| `checkpoint()` 与从 checkpoint 启动 | 采纳，类型化 | Multi-agent（`fork_turns`） |
| 压缩，`history_replaced` | 采纳，见 [R6](#11-review-决策清单) | Multi-agent（自动压缩） |
| `observe` 与子 engine 关联 | 采纳 | Multi-agent（按 agent 归属） |
| `withdraw`、`yieldAt`、`saveCheckpoint` 与 `checkpointAfterBytes` | 形状保留；没有已知消费者，见 [R4](#11-review-决策清单) | 无 |
| provider 传输、登录、模型目录、图片缩放、标题生成 | 不属于 runtime | 不适用 |

本契约有三处不同于 fxEngine：`tool_calls` 停止原因、从消息构造 checkpoint、保真的类型。理由见 [R1 到 R3](#11-review-决策清单)。

## 7. 现有行为的去留

| 现有行为 | 处理 |
| --- | --- |
| 混合轮整轮交还 | 删除。自有调用执行，调用方的调用未决，turn 以 `tool_calls` 结束 |
| `ApprovalPolicy` | 删除。授权在工具内部 |
| 每个工具 30 秒超时 | 从循环删除。工具自己限时，并响应取消信号 |
| 总预算 120 秒 | 删除。由调用方取消；有 journal 时可以 yield |
| 连续 3 轮错误即截断 | 删除。模型看到错误结果，步数上限兜底 |
| 合成的截断终止（`max_tool_iterations`、`tool_errors`） | 由 `max_model_turns` 停止原因代替 |
| 非流式控制器 | 删除。收集事件流得到同样的结果 |
| 按轮聚合的工具状态 | 删除。每个调用有自己的结果 |
| BRO 的 `RecoveryRequired` 与拒绝重放 | 随 BRO 退役。由[第 5.9 节](#59-恢复)的规则代替 |
| BRO 的审批、验证命令、工作区授权、子 agent 调度 | 随 BRO 退役，runtime 里没有对应物 |

原生 Responses item 不能与被拦截的调用混排，这条限制留在网关的适配层：它是线协议的约束，不是对话控制的约束。

## 8. 目标 API 的映射

### 8.1 Message threads

| Threads 语义 | 契约里的对应 |
| --- | --- |
| 响应 `id` | 该 turn 结束后的 head |
| `previous_message_id`，每个 `id` 只能继续一次 | `append` 的 `expected` |
| `thread_already_continued` | fenced 错误，且占用 head 的 turn 已结束 |
| `thread_continue_in_flight` | fenced 错误，且占用 head 的 turn 未结束；存储从 `marks` 得知 |
| 错误在模型运行之前返回 | turn 的第一条记录是 barrier |
| 继续请求里的 `tool_result` | 回答未决调用的输入；上一个 turn 以 `tool_calls` 结束 |
| `pause_turn` 后用空 `messages` 继续 | `resume` |
| `thread_fingerprint_mismatch` | 网关在 `open` 之前做严格校验；runtime 只报告元数据差异 |
| 过期、`thread_not_found`、调用方重放 | 存储的过期策略；重放即从消息构造一个新对话 |

### 8.2 Multi-agent

每个 agent 是一个 engine，有自己的对话和压缩。agent 树、邮箱和并发上限在网关。

| Multi-agent 语义 | 契约里的对应 |
| --- | --- |
| `spawn_agent` | 新开一个 engine；`fork_turns` 用父对话的 `checkpoint()` 作为起点 |
| `followup_task` | 目标 engine 的 `follow_up` |
| `send_message` | 目标 engine 运行中 turn 的 `steer`；没有 turn 运行时留在邮箱里 |
| `interrupt_agent` | 目标 turn 的 `cancel` |
| `wait_agent`、`list_agents` | 网关实现的宿主工具 |
| 六个动作本身 | 网关实现的宿主工具，渲染为 `multi_agent_call` 和 `multi_agent_call_output` |
| 调用方的 `function_call` | 该 agent 的 turn 以 `tool_calls` 结束 |
| HTTP 响应完成的条件 | 树里没有运行中的 turn |
| `response.inject` | 向等待的 agent 提交工具结果，开始它的下一个 turn |
| `store: false` 加完整重放 | 从重放的 item 为每个 agent 构造对话 |
| `agent.agent_name` 归属 | 网关按 engine 给事件打标 |

## 9. 兼容、迁移与流程

- **现有的内联 server tool。** 普通的 Chat、Messages 和 Responses 请求继续支持 MCP、web search、web fetch、advisor、subagent 和 fusion。它们成为无 journal engine 上的宿主工具，配置格式不变。
- **可观察的变化。** 混合轮不再整轮交还；截断的终止原因改变；同一响应里的只读工具并行执行。这些改动 [协议 codec](protocol-codecs.md) 和本项目的其它页面，需要各自的兼容说明。
- **包策略。** 新的 crates.io 包需要按 [Cargo 包规则](../../repository/README.md#cargo-packages)先合并一个单独的策略 PR。移除 `bitrouter-bro` 不等于授权替换。BRO 退役后网关是唯一的消费者，策略 PR 需要说明为什么应用内模块不能满足需要（[R9](#11-review-决策清单)）。
- **BRO 退役。** 它是一个独立的变更：移除应用、[BRO 行为规范](../bro/README.md)、发布配置、更新通道和 skill 里的引用。本文只声明 runtime 不承接 BRO 的本地功能。
- **顺序。** 先取代现有循环并保持无状态行为，再加 journal 和 Message threads，最后加 Multi-agent。每一步都带着自己的规范修改和测试。

## 10. 验证

实现时本文升级为 `specs/protocol/` 下的独立项目，带 `runtime/<SemVer>` 标识、journal 记录的 schema 和可执行证据：

- 一组一致性向量：给定 journal，期望的折叠状态和 `resume` 的下一步。向量覆盖[第 5.9 节](#59-恢复)表里的每一行。
- 存储义务的测试：`expected` 不匹配被拒绝；`idempotency_key` 重试不产生第二条记录；barrier 的确认顺序。
- 在每条 barrier 前后注入进程终止，检查没有副作用被执行两次，也没有被 fenced 的写入方发出模型请求。
- 现有的[循环结束测试](../../../apps/bitrouter/src/gateway/pipeline/server_tools/loop_finish_tests.rs)和拼接器测试迁移到新实现上，作为行为基准。
- [流式工具循环](../streaming-tool-loop/README.md)的行为套件保持通过。
- Message threads 和 Multi-agent 各自带端到端的行为测试，使用官方 SDK 作为客户端。

## 11. Review 决策清单

| # | 问题 | 建议 |
| --- | --- | --- |
| R1 | 调用方执行的工具怎么表达。方案一：增加 `tool_calls` 停止原因，工具结果作为下一个 turn 的输入。方案二：只用 fxEngine 已有的功能，把调用方工具当作幂等宿主工具，用 handoff 暂停、`resume` 重跑来回填结果。 | 方案一。方案二要求每个带调用方工具的请求都有 journal，而绝大多数请求是无状态的。 |
| R2 | 对话能否从调用方重放的消息构造。 | 能。无状态请求和两个目标 API 的重放路径都需要。 |
| R3 | 事件和记录是否使用 `bitrouter-ai` 的类型并原样保留 provider 内容。 | 是。thinking 签名、加密的 reasoning 和原生 item 不能经过有损的语义事件。 |
| R4 | `withdraw`、`yieldAt`、`saveCheckpoint` 没有已知消费者。现在实现，还是等消费者出现。 | 等消费者出现。 |
| R5 | steer 是否像 fxEngine 那样打断正在流式输出的回复。 | 不打断，只在下一次模型请求时放入。被打断的回复已经计费，而且在 Responses 里没有对应的表示。 |
| R6 | 压缩由谁触发，摘要请求由谁发出。 | 随 Multi-agent 落地时再定；在那之前不实现 `history_replaced`。 |
| R7 | 崩溃后重新请求模型会产生新的上游计费。BRO 现在拒绝重放。 | 采纳 fxEngine 的语义并照常计量；崩溃循环保护限制次数。 |
| R8 | journal 记录的版本字段用什么形式。 | 每条记录带 `spec_version`；beta 期间只读当前版本。 |
| R9 | runtime 的包形式。 | 由维护者在策略 PR 里决定；本文按独立 crate 描述依赖边界。 |
| R10 | `max_model_turns` 和并行上限的缺省值。现有循环是 10 轮，fxEngine 并行上限是 16。 | 缺省 10 和 16，都可配置。 |
| R11 | 混合轮行为的变化是否需要过渡期或开关。 | 不需要开关；在变更说明里列出新旧结果。 |
