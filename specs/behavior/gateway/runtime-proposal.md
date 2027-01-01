# Runtime 契约设计提案

> **设计提案，尚未实现。** 本文描述拟议的 `bitrouter-runtime` 契约，供 review 使用。
> 已发布的行为仍由 [gateway 行为](README.md) 和 [协议 codec](protocol-codecs.md) 定义。
> 设计基线：`b92083a`（2027-01-01）。fxEngine 参照版本：
> [`vercel-labs/fx@0944b04`](https://github.com/vercel-labs/fx/tree/0944b0497c39e7d66e7f6f115d3d68b4cbb3054d)。

## 1. 已确定的目标与待决定的范围

已经确定：

- **BRO 整体退役。** 不只是替换它的循环，应用本身废除。
- **服务端循环抽成独立的 runtime。** 它取代网关内部的 server tool loop。本文称它为 `bitrouter-runtime`。
- **runtime 的包形式在实现完成后决定。** 实现期间不新增 crates.io 包。代码按[第 4 节](#4-分层与所有权)的边界组织，之后可以原样抽出。
- **功能集以 fxEngine 为准。** 支持 fxEngine 的全部对话控制功能，移除现有循环里 fxEngine 不支持的功能。
- **目标消费者是 OpenAI Multi-agent。** Anthropic Message threads 暂不在本文范围内。
- **调用方执行的工具只用 fxEngine 已有的功能表达。** runtime 不区分工具归谁，也不为此增加停止原因。见[第 5.8 节](#58-调用方执行的工具)。
- **支持 `save_checkpoint`、`yield_at`、`withdraw` 和 `turn_id`。**
- **steer 和压缩的机制归 runtime，策略归网关。**
- **放宽 fxEngine 的两条限制。** `yield` 和 handoff 不要求 journal；对话可以从停在 turn 中途的历史打开。无状态请求靠它们工作。
- **线协议以官方 Multi-agent 指南为唯一基线。** 不以任何未发布的实现为依据。官方没有规定的部分由本文决定，见[第 8.1 节](#81-从公开历史重建)。
- **跨响应的 turn 里，每个调用的结果都随输出携带。** 公开的形式带不下完整结果时，用加密内容携带，放在调用自己的结果字段里，不增加 item 或字段。
- **Chat Completions 保留整轮交还。** 它没有表达路由自有调用的形式。混合轮的新行为只用于 Responses 和 Messages。见[第 5.8 节](#58-调用方执行的工具)。
- **崩溃后重发在途的模型请求，并照常计费。** 次数由崩溃循环保护限制。见[第 5.10 节](#510-恢复)。
- **对话记录和事件使用 `bitrouter-ai` 的类型。** provider 内容原样保留，不经过 fxEngine 那样的有损语义事件。thinking 签名、加密的 reasoning 和原生 item 因此可以重放。
- **steer 不截断正在输出的回复。** 它在下一次模型请求时放入。被截断的 reasoning item 无法重放。
- **工具可以读取它所在 step 之前的对话快照。** 快照只读。`fork_turns` 发生在父 agent 的 turn 中途，此时不能导出 checkpoint，所以用它作为子 agent 的起点。
- **放下 turn 时写一条 `turn_handed_off` 记录。** 之后的 `resume` 不把它计为崩溃，也不告诉模型发生过中断。
- **`max_model_turns` 缺省 10，每个响应重新计数。** 它从这次 `prompt` 或 `resume` 开始计，与 fxEngine 相同，所以调用方自己的工具往返不消耗它。只读调用的并行上限缺省 16。两者都可配置。
- **journal 的每条记录带 `spec_version`。** beta 期间只读当前版本。
- **混合轮行为的变化不加开关。** 变更说明列出新旧结果。
- **`agent_message` 在消息进入接收方的模型请求时输出。** 响应结束时仍在排队的消息排在最后输出。见[第 8.1 节](#81-从公开历史重建)。
- **加密内容用现有的部署密钥，绑定响应的所有者。** `agent_message` 另外绑定作者和接收方。
- **公开的调用 ID 由网关签发。** `Model` 的实现在调用进入 runtime 之前换掉模型给出的 ID。它同时是 execution ID，在重跑和重放之间不变。这只用于在 engine 上运行的请求，也就是声明了网关工具或开启了 Multi-agent 的请求；其它请求保持 provider 的 ID，provider 侧的续接因此不受影响。OpenAI 和 DeepSeek 的端点已验证接受；Anthropic 的端点还没有验证，见[第 11 节](#11-review-决策清单)。

本文中“fxEngine 的功能”指它的对话控制语义：turn、事件流、工具排序、steer、follow-up、取消、yield、journal、恢复和 checkpoint。
不包括它捆绑的 provider 传输、登录、模型目录、图片缩放和标题生成，这些在 BitRouter 属于 pipeline。

尚未决定的项见[第 11 节](#11-review-决策清单)。

## 2. 当前实现与差距

| 当前事实 | 需要改变的行为 |
| --- | --- |
| [非流式控制器](../../../apps/bitrouter/src/gateway/pipeline/server_tools/loop_controller.rs)和[流式拼接器](../../../apps/bitrouter/src/gateway/pipeline/server_tools/stream.rs)各自实现一遍循环 | 只有一个 engine；非流式结果由收集同一条事件流得到 |
| 循环随请求结束，没有日志，不能恢复 | 可选的 journal；另一个进程可以继续同一个 turn |
| 一轮里只要出现调用方工具，[整轮交还](../../../apps/bitrouter/src/gateway/pipeline/server_tools/classify.rs)，路由自有的调用也不执行 | 在 Responses 和 Messages 上，自有调用照常执行；调用方的调用由代理工具等待结果，网关放下 turn 并结束响应。Chat Completions 不变 |
| 工具顺序执行，状态按轮聚合 | 按 `idempotent` 和 `writes` 排序和并行；每个调用有自己的结果 |
| [审批接缝](../../../apps/bitrouter/src/gateway/pipeline/server_tools/approval.rs)只有全部放行一种实现 | 删除接缝；授权在工具内部完成 |
| [上限](../../../apps/bitrouter/src/gateway/pipeline/server_tools/config.rs)：10 轮、每个工具 30 秒、总预算 120 秒、连续 3 轮错误 | 保留模型步数上限；总预算改为 `yield_at`；其余由工具自身负责 |
| advisor、subagent、fusion 通过[嵌套补全](../../../apps/bitrouter/src/gateway/pipeline/server_tools/nested.rs)各做一次模型调用 | 仍是宿主工具；需要多步时在工具内部开一个子 engine |
| [入口](../../../apps/bitrouter/src/gateway/http.rs)拒绝 `multi_agent.enabled` | 由 runtime 之上的网关层实现，见[第 8 节](#8-multi-agent-的映射) |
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
- steer 会截断正在流式输出的回复；工具运行期间到达的 steer 等工具结束。
- engine 自己压缩历史：按上下文窗口的比例自动触发，用对话的模型写摘要。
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

### 3.3 Steer 与压缩的官方语义

- OpenAI 的 [mid-turn steering](https://developers.openai.com/api/docs/guides/steering) 只在 WebSocket 上提供。服务端先完成当前的 output item 和已在运行的托管工具，再用新输入开一个后续响应。
- 同一份指南规定：响应在等调用方工具结果时，steer 保持排队，并排在下一次输入的最前面。
- OpenAI 的[压缩](https://developers.openai.com/api/docs/guides/compaction)在响应中途触发：输入超过 `compact_threshold` 时，服务端在同一条流里发出一个不透明的 compaction item，然后继续推理。
- Anthropic 的[压缩](https://platform.claude.com/docs/en/build-with-claude/compaction)有两种：阈值式在请求中途由 API 触发；按需式由调用方单独发一个请求，得到一个带签名的 `compaction` block。

## 4. 分层与所有权

runtime 拥有：

- 对话状态机，turn 和 step 的顺序；
- 工具批次的排序和并行；
- journal 记录的格式、折叠规则和恢复规则；
- 已接受输入（steer、follow-up）的队列，以及它们进入模型请求的时机；
- 历史被替换的时机和不变量。

网关拥有：

- `Model` 的实现：pipeline、fallback、计量和结算；
- 工具的实现和授权：MCP、web search、web fetch、advisor、subagent、fusion；
- 调用方工具的代理，以及何时放下一个 turn；
- 压缩的策略：阈值、token 计数、摘要请求和 compaction item 的格式；
- journal 的存储后端、过期时间和并发租约；
- agent 树：命名、邮箱、并发上限和六个托管动作；
- 线协议渲染、继续请求的配置校验、鉴权和租户边界。

runtime 只依赖 `bitrouter-ai` 的类型和异步基础库。它不依赖 HTTP、数据库、配置或任何网关模块。

## 5. 契约

### 5.1 术语

- **对话（conversation）**：一个 engine 持有的有序消息记录，加上指令、工具声明和模型设置。
- **turn**：一次输入以及 engine 为回答它所做的全部事情，直到以一个停止原因结束。
- **step**：turn 里的一次模型请求，加上它产生的工具批次。
- **execution ID**：一次工具调用的标识，取模型给出的调用 ID。调用重跑时保持不变。
- **head**：journal 最后一条记录的游标。
- **开放的 turn**：已经开始、还没有结束记录的 turn。它可以没有任何进程在运行。

### 5.2 Engine

| 操作 | 语义 |
| --- | --- |
| `open` | 用模型、工具、指令和上限创建 engine，再给它一段起始对话、一个 checkpoint 或一个 journal。有 journal 时先 `load` 再折叠出状态。空的 journal 可以同时给出起始对话，它成为第一条记录。 |
| `prompt(input, options)` | 开始一个 turn。同一时刻只有一个 turn 运行；有开放的 turn 时拒绝。选项是 `turn_id` 和 `yield_at`。 |
| `resume(options)` | 继续开放的 turn，或开始下一个排队的 follow-up。没有可做的事时返回空。选项是 `on_ambiguous` 和 `yield_at`。 |
| `follow_up(input)` | 排队一个输入，在当前 turn 结束后作为独立的 turn 运行；没有 turn 运行时立即开始。 |
| `checkpoint()` | 没有开放的 turn 时，导出整段对话。 |
| `close()` | 停止接受操作并释放资源。 |

- 输入是一条或多条消息。工具结果不是输入，它们只通过工具进入对话。
- `turn_id` 由调用方给出。用同一个 ID 重试，会继续或回答原来的 turn，不会开始第二个。
- 起始对话是一个 checkpoint，或调用方重放的一组消息。它的末尾可以是一个开放的 turn：最后一条 assistant 消息里的调用还缺结果。`resume` 继续它。
- runtime 不替 provider 校验对话是否合法；它只保证自己写入的记录自洽。
- `prompt` 和 `resume` 立即返回 turn。在它第一次被轮询之前，不发请求，不运行工具；此前给出的 steer 和取消先生效。宿主可以先等到第一个模型请求打开，再发送 HTTP 响应头，因此首个错误的状态码得以保留。
- 上限有两个，都可配置：`max_model_turns` 缺省 10，只读调用的并行上限缺省 16。
- `max_model_turns` 计这次 `prompt` 或 `resume` 以来的模型回复。达到上限时，最后一个回复的工具仍然执行，所以每个调用都有结果。
- 历史不为空时，`prompt` 可以不带输入：在现有历史上开始一个新 turn。

### 5.3 Turn

- turn 是单消费者的事件流，加一个在 turn 停止后可读的结果：停止原因、累计用量和最后一次 provider 终止原因。
- 丢弃事件流等于取消这个 turn。
- `cancel()` 结束 turn。缺结果的调用得到错误结果，已经输出的文本保留，被打断的回复的其余部分丢弃。这些记录和 turn 的结束在同一次 `append` 里写入，所以不存在“已取消、未结束”的状态。
- `cancel(handoff)` 停止这个进程对 turn 的工作，turn 保持开放。运行中的工具收到取消信号。结果是 `cancelled`，带 handoff 标记。
- `steer(input, id)` 把引导内容放到这个 turn 的下一次模型请求里，不打断正在输出的回复。工具运行期间到达的 steer 等工具结束。输入是消息。同一个 turn 里每个 `id` 只能用一次。turn 先结束时，steer 失败，模型没有看到它。
- turn 以任何方式停止时，包括 yield 和 handoff，还没放入的 steer 都被撤回，随结果交还宿主。宿主决定重新投递还是丢弃。fxEngine 在 yield 和 handoff 时保留它们。
- `withdraw(id)` 在模型看到之前撤回一个 steer。它回答 `withdrawn` 或 `already_placed`。
- 取消、handoff 和丢弃事件流以先发生的为准。先 handoff 再丢弃事件流，turn 仍然开放。
- `yield()` 在下一个安全点停止 turn：第一次之后的某次模型请求之前。turn 以 `yielded` 停止并保持开放，`resume` 继续它时不告诉模型发生过中断。
- `yield_at` 是一个时刻。过了它，turn 在下一个安全点停止，效果与 `yield()` 相同。
- `yield` 和 handoff 不要求 journal。没有 journal 时，只有用历史重新打开的对话能继续这个 turn。

### 5.4 事件

| 事件 | 内容 |
| --- | --- |
| `model` | 当前 step 的一个 provider 流片段，按到达顺序原样转发 |
| `step_end` | 一次模型请求结束：provider 的终止原因、回复的完整内容，以及这次 `prompt` 或 `resume` 以来的累计用量 |
| `tool_start` | 一次调用开始：execution ID、工具名、输入，以及它是不是重跑 |
| `tool_end` | 这次调用结束：输出，以及它是否是错误。runtime 为没有结果的调用补写的错误结果也发出它；没有开始过的调用没有 `tool_start` |
| `input` | 一个 steer 进入 turn，随它所在的模型请求出现 |
| `history_replaced` | 历史被替换，随它之后的第一次模型请求出现 |

runtime 转发全部片段，包括工具调用的片段，从不重排。
某个调用的片段要不要展示给调用方、以什么 item 展示，由适配层按工具决定。
已保存的结果在恢复时不重新发出 `tool_start` 和 `tool_end`。

### 5.5 停止原因

| 停止原因 | 含义 |
| --- | --- |
| `end_turn` | 模型的 step 以终止结束，runtime 没有剩余的工作 |
| `max_output_tokens` | provider 报告输出达到上限 |
| `max_model_turns` | 这次 `prompt` 或 `resume` 达到模型步数上限 |
| `refused` | provider 报告拒绝或内容过滤 |
| `cancelled` | turn 被取消；带 handoff 标记时，turn 保持开放 |
| `yielded` | turn 在安全点停止并保持开放 |

结果同时原样保留最后一个 step 的 provider 终止原因，包括 runtime 不解释的原生值。
只有 provider 以完整的 `stop` 或 `tool_calls` 终止的 step 才会执行工具。被截断的调用即使参数是合法 JSON 也不执行；它得到一个错误结果，所以历史里没有缺结果的调用，对话可以继续。
模型请求失败、journal 写入失败和崩溃循环让 turn 以错误结束，而不是以停止原因结束。
失败的 turn 保留它的输入、已完成的 step 和结果，与取消相同。fxEngine 会丢弃它们；但这些内容可能已经输出给调用方，丢弃会让之后的重建与它不一致。

### 5.6 Model 接缝

`Model` 接受完整的提示（指令、工具声明、消息）和取消信号，返回一条 provider 流。
一次调用对应一个 step。路由、fallback、重试、计量和结算都在实现内部，runtime 只累加它报告的用量。
provider 自己执行的工具（例如原生 web search）随流原样通过，runtime 不拦截。
一个 step 可以报告 provider 已经替换了历史的前缀，见[第 5.11 节](#511-历史替换)。

### 5.7 工具

- 每个工具声明名称、描述、输入 schema、`idempotent` 和 `writes`。`idempotent` 必须显式给出；`writes` 缺省为 `idempotent` 的反面。
- 工具集在 `open` 时固定。它的 schema 哈希记入 checkpoint 的元数据。
- 调用的上下文包含取消信号、execution ID、对话 ID、宿主传入的上下文，以及这个 step 之前的对话快照（只读）。
- 工具失败作为错误结果交给模型，不让 turn 失败。
- runtime 只排序，不授权。校验输入和授权动作是工具自己的事；拒绝也是一个错误结果。
- 只等待外部结果的工具另外声明 `waits`。它不占并行上限的名额，宿主据此判断一个 turn 是否只剩等待。
- 一次模型响应里的调用按这个规则排序：`idempotent` 且不 `writes` 的调用并行执行，上限缺省 16；其余调用单独执行，等它前面的调用全部结束。
- `idempotent` 且不 `writes` 的调用可以在记录写入的同时开始。其余调用只在它的意图记录持久化之后开始，所以它的 execution ID 不会改变。
- 意图只列出此刻开始的调用。还没开始的调用没有意图，所以“从未开始”和“可能已部分执行”可以区分。
- 取消信号发出后，工具的 future 可能不再被轮询。需要等待的清理工作放在宿主自己的任务里。

### 5.8 调用方执行的工具

runtime 不区分工具归谁。调用方定义的函数由网关登记为一个**代理工具**：`idempotent`，不 `writes`。
它的执行只做一件事：结果已经在网关手里就返回，否则等待，直到结果到达或收到取消信号。

1. 模型发出调用。runtime 照常写意图并启动代理。网关把这个调用渲染给调用方。
2. 一个 turn 里仍在运行的工具都是在等外部结果的代理时，网关用 `cancel(handoff)` 放下它，并结束响应。
3. 下一个请求带来结果。网关用 journal 或重放的历史打开对话，然后 `resume`。
4. runtime 按[恢复规则](#510-恢复)用同一个 execution ID 重跑有意图、没有结果的幂等调用。代理返回调用方给的结果。
5. 结果还没到的代理继续等。全部结果到齐后，runtime 发下一次模型请求。

由此得到的行为：

- 同一个 turn 可以跨多个响应。每个响应的终止和用量由网关从 `step_end` 得到。
- 排在等待中调用之后的非幂等或 `writes` 调用不会开始，直到前面的结果到达。无状态响应里，这样的自有调用带一个加密的“未开始”标记输出；下一个请求在前面的结果到齐后执行它，并用同一个 ID 输出完整结果。
- 无状态历史重放两次，“未开始”的调用就执行两次。`store: true` 避免这一点。
- 等待期间到达的 steer 排队，随结果之后的模型请求进入对话。
- 连接保持打开时（WebSocket），代理一直等到结果被注入，turn 不需要放下。
- 等待外部事件的托管动作（`wait_agent`）是同一种工具。
- 普通请求里，调用方没有给齐上一个回复的全部结果时，请求以 400 被拒绝。Multi-agent 请求接受部分结果。

无状态请求里，同一个 turn 中已经执行的调用必须能随输出回到下一个请求。这要求线协议有表达路由自有调用和结果的形式：

| 线协议 | 形式 | 混合轮 |
| --- | --- | --- |
| Responses | `mcp_call` | 自有调用执行 |
| Messages | `mcp_tool_use` 和 `mcp_tool_result` | 自有调用执行 |
| Chat Completions | 没有；[codec](../../../crates/bitrouter-ai/src/conversion/protocol/chat_completions.rs) 丢弃路由执行的调用 | 整轮交还，与现在相同 |

整轮交还不需要 runtime 的新功能。网关的 `Model` 实现先看到模型的整个回复。在 Chat Completions 上，一个 step 同时含有两种调用时，网关让这个 step 里路由自有的工具也按代理工具执行：不运行，等调用方的结果。

### 5.9 Journal

存储接口有三个操作，存储不解析记录内容：

| 操作 | 义务 |
| --- | --- |
| `load()` | 返回最新的 checkpoint（如果有）、它之后的记录（从旧到新）和 head。空对话返回空。 |
| `append(expected, idempotency_key, data, barrier, marks)` | 存一批记录并返回它的游标。一批要么全部存下，要么都不存。`expected` 不是当前 head 时必须以 fenced 错误拒绝。相同的 `idempotency_key` 重试返回原来的游标，这项检查先于 `expected`。 |
| `save_checkpoint(through, data)` | 存一个覆盖到 `through` 为止的 checkpoint。之后的 `load` 从它开始。 |

- engine 同一时刻只发出一个 `append`。在途期间发生的变化合并进下一批。
- 属于同一次状态变化的记录不会分在两批里。例如最后一个回复和 turn 的结束总是一起存下，恢复因此不需要处理只存了一半的变化。
- 存储可以在 `barrier` 为假的记录持久化之前确认它，前提是保持顺序；确认一条 `barrier` 为真的记录，意味着它和它之前的全部记录都已持久化。
- `marks` 告诉存储 turn 的开始、结束、yield、handoff 和被接受的输入，让存储不读记录就能跟踪 turn。
- 被 fenced 的 engine 立即停止：不再发模型请求，不再启动工具。
- turn 结束时，上一个 checkpoint 之后的记录超过阈值（缺省 1 MiB），engine 就保存一个 checkpoint。

以下记录必须是 barrier：

1. 一个进程为某个 turn 写的第一批记录（开始或继续），先于它的任何模型请求和工具；
2. 包含非 `idempotent` 或 `writes` 调用的意图记录，先于这些调用开始；
3. 确认一个输入被接受或撤回的记录，先于向调用方确认；
4. 替换历史的记录，先于使用新历史的模型请求；
5. 让 turn 停止的记录（提交、失败、yield、handoff），先于结果可读。

记录集合对应 fxEngine 的 journal；名称和 JSON 形状在实现时由 schema 固定。每条记录带 `spec_version`。beta 期间 engine 只读当前版本，遇到其它版本时拒绝打开对话，不猜测：

| 记录 | 写入时机 |
| --- | --- |
| `conversation_seeded` | 空的 journal 从一段起始对话开始，只能是第一条。fxEngine 没有这条记录 |
| `input_accepted` | 收到 prompt、steer 或 follow-up，在模型看到它之前 |
| `input_withdrawn` | 一个 steer 在被放入模型请求之前撤回，或 turn 停止时还没有放入 |
| `turn_progress` | 模型请求携带新内容之前：开始 turn 的输入、steer，或中断说明 |
| `step_ended` | 模型的回复到达：完整内容、终止原因和用量。fxEngine 把它写进下一条 `turn_progress` |
| `tool_intent` | 调用开始时，只列出此刻开始的调用 |
| `tool_result` | 批次里一个调用结束，带模型将看到的内容 |
| `turn_committed` | turn 以一个停止原因结束，包括取消；带停止原因、用量和 provider 的终止原因，供 `turn_id` 重试时回答 |
| `turn_failed` | turn 以错误结束，包括崩溃循环 |
| `turn_yielded` | turn 在安全点停止 |
| `turn_handed_off` | 宿主放下了开放的 turn。fxEngine 没有这条记录 |
| `turn_resumed` | 开放的 turn 被继续，带累计的崩溃次数，先于任何重跑或请求。yield 和 handoff 之后次数不变 |
| `history_replaced` | 替换之后的完整历史，以及开放的 turn 从哪里开始 |

每条记录带序号和所属 turn 的序号。序号从 1 开始，没有空洞。
读取方遇到不支持的版本、未知的记录或成员时拒绝整个 journal，不跳过单条记录。

### 5.10 恢复

`resume` 按折叠出的状态决定下一步。它从不猜测一个副作用是否发生过。
从重放的历史打开的对话按同一张表处理：缺结果的调用视为有意图、没有结果，宿主标明“未开始”的除外。

| 折叠出的状态 | `resume` 的行为 |
| --- | --- |
| 没有开放的 turn，有排队的 follow-up | 开始它 |
| 没有开放的 turn，没有排队的输入 | 返回空 |
| 开放的 turn 已 yield 或被放下 | 继续，不告诉模型发生过中断，不计为崩溃 |
| 没有缺结果的调用 | 发下一次模型请求 |
| 进程在 turn 运行时停止 | 先写 `turn_resumed`，再继续；下一次模型请求告诉模型 turn 被中断过，每个 turn 只说一次 |
| 调用没有意图 | 从未开始：按顺序执行 |
| 调用有意图没有结果，工具 `idempotent` | 用同一个 execution ID 重跑 |
| 调用有意图没有结果，工具不 `idempotent` | 询问宿主的 `on_ambiguous`；宿主不要求重跑时，模型得到一个错误结果，说明调用可能已部分执行 |
| 调用已有结果 | 保留结果，不重跑 |
| 同一个 turn 已崩溃三次 | 不继续：不发请求，不运行工具，turn 以 `crash_loop` 错误结束 |

重新请求是一次新的上游请求，照常计量和结算。中断前那次请求的用量如果没有被报告，就不计入；runtime 不估算它。

### 5.11 历史替换

压缩是一次历史替换。runtime 提供机制，不决定何时压缩，也不写摘要。

- 每次模型请求之前，runtime 把当前历史和最近的用量交给宿主的钩子。钩子回答“保持”或给出替换后的历史。
- `Model` 的一个 step 也可以报告 provider 已经替换了历史的前缀。runtime 按同样的方式应用它。
- 替换只发生在模型请求之前，或没有 turn 运行时。
- 模型请求之前所有调用都已有结果，所以替换后的历史里开放的部分必须自洽：有调用缺结果，或结果找不到调用时，runtime 拒绝这次替换并保持原历史。
- 排队的 steer 在替换之后才放入，所以不会被摘要覆盖。
- 替换写成一条 `history_replaced` 记录，并发出同名事件，供适配层在流里发出 compaction item。

阈值、token 计数、摘要用哪个模型、item 的格式和加密，都在钩子和 `Model` 的实现里。
单独的压缩入口（`compaction_trigger`、`/responses/compact`）不运行 turn，不经过 runtime。

### 5.12 Checkpoint

- checkpoint 是带版本、有大小上限的整段对话，只在没有开放的 turn 时导出。
- 它记录 runtime 版本、工具 schema 哈希和模型。加载时发现不一致，runtime 报告差异并照常加载；是否拒绝由宿主决定。
- 已接受、还没开始的 follow-up 是 checkpoint 的一部分。
- 起始对话只能和空的 journal 同时给出。

### 5.13 观测

runtime 通过一个宿主提供的回调报告语义事件：turn、模型调用、工具调用的开始和结束。
回调抛出的错误不让 agent 的工作失败或重试。观测是尽力而为的，不是持久的追踪记录。
宿主创建的子 engine 可以关联到父调用。网关把这些事件映射到自己的 span；runtime 不依赖任何追踪库。

## 6. 与 fxEngine 的对照

| fxEngine | 本契约 | 消费者 |
| --- | --- | --- |
| `prompt`、事件流、`result` | 采纳；事件原样透传 provider 片段 | 取代现有 server tool loop |
| 宿主工具、`idempotent`、`writes`、并行批次 | 采纳 | 取代现有 server tool loop |
| provider 执行的工具 | 采纳，随流通过 | 取代现有 server tool loop |
| 步数上限，`max_model_turns` | 采纳，作为配置项 | 取代现有 server tool loop |
| 丢弃事件流即取消 | 采纳 | 取代现有 server tool loop |
| `cancel({ reason: "handoff" })` | 采纳；不要求 journal | 调用方执行的工具 |
| `resume`、`onAmbiguous` | 采纳；也用于从历史打开的对话 | 调用方执行的工具 |
| `yield()`、`yieldAt` | 采纳；不要求 journal | 取代总预算；优雅停机 |
| `followUp` | 采纳 | `followup_task` |
| `steer` | 采纳；不打断回复，输入是消息 | `send_message` |
| `withdraw` | 采纳 | 放下 turn 时收回还没放入的消息 |
| `cancel()` 作为打断 | 采纳 | `interrupt_agent` |
| `checkpoint()` 与从 checkpoint 启动 | 采纳，类型化 | `store: true` 的响应边界 |
| 压缩，`history_replaced` | 机制采纳；策略在宿主 | Multi-agent 的自动压缩 |
| `observe` 与子 engine 关联 | 采纳 | 按 agent 归属 |
| `persistence`：`load`、`append`、`expected`、`barrier`、`marks` | 采纳 | `store: true` |
| `saveCheckpoint`、`checkpointAfterBytes` | 采纳 | `store: true` |
| `turnId` 幂等重试 | 采纳 | `store: true` 的继续请求重试 |
| 写入日志的取消、崩溃循环保护 | 采纳 | `store: true` |
| checkpoint 元数据不一致的报告 | 采纳 | 继续请求的配置校验 |
| provider 传输、登录、模型目录、图片缩放、标题生成 | 不属于 runtime | 不适用 |

本契约有以下几处不同于 fxEngine：

1. `yield` 和 handoff 不要求 journal，对话可以从停在 turn 中途的历史打开。
2. handoff 写一条记录。
3. 事件和记录保留 provider 的原始内容。
4. steer 不截断正在输出的回复。
5. 压缩的策略在宿主；工具可以读取对话快照。
6. turn 停止时，还没放入的 steer 交还宿主。
7. 失败的 turn 保留已完成的内容；被截断的回复结束 turn，不自动续写。
8. 有开放的 turn 时 `prompt` 拒绝；fxEngine 静默结束那个 turn。
9. 取消是一次原子的状态变化，没有单独的取消标记。

## 7. 现有行为的去留

| 现有行为 | 处理 |
| --- | --- |
| 混合轮整轮交还 | 在 Responses 和 Messages 上删除：自有调用执行，调用方的调用由代理等待。Chat Completions 保留 |
| `ApprovalPolicy` | 删除。授权在工具内部 |
| 每个工具 30 秒超时 | 从循环删除。工具自己限时，并响应取消信号 |
| 总预算 120 秒 | 普通请求改为 `yield_at`：到时后不再发起新的模型请求。Multi-agent 请求不设，见[第 8 节](#8-multi-agent-的映射) |
| `server_tools.max_iterations` | 保留含义：配置为 N 时最多 N 轮工具、N+1 次模型请求；超出的调用得到错误结果。没有配置时，模型请求的上限从 11 次变为 10 次 |
| 连续 3 轮错误即截断 | 删除。模型看到错误结果，步数上限兜底 |
| 合成的截断终止（`max_tool_iterations`、`tool_errors`） | 由 `max_model_turns` 和 `yielded` 停止原因代替 |
| 非流式控制器 | 删除。非流式请求仍以非流式方式请求上游，响应由各 step 的完整回复组成。Chat Completions 只返回最后一个 step，与现在相同；Responses 和 Messages 返回全部 step |
| 按轮聚合的工具状态 | 删除。每个调用有自己的结果 |
| BRO 的 `RecoveryRequired` 与拒绝重放 | 随 BRO 退役。由[第 5.10 节](#510-恢复)的规则代替 |
| BRO 的审批、验证命令、工作区授权、子 agent 调度 | 随 BRO 退役，runtime 里没有对应物 |

原生 Responses item 不能与被拦截的调用混排，这条限制留在网关的适配层：它是线协议的约束，不是对话控制的约束。

## 8. Multi-agent 的映射

每个 agent 是一个 engine，有自己的对话和压缩。agent 树、邮箱和并发上限在网关。

| Multi-agent 语义 | 契约里的对应 |
| --- | --- |
| 六个动作本身 | 网关实现的宿主工具，渲染为 `multi_agent_call` 和 `multi_agent_call_output` |
| `spawn_agent` | 新开一个 engine；`fork_turns` 用工具上下文里的对话快照作为起点 |
| `followup_task` | 目标 engine 的 `follow_up` |
| `send_message` | 目标 engine 运行中 turn 的 `steer`；没有 turn 运行时留在邮箱里 |
| `interrupt_agent` | 目标 turn 的 `cancel` |
| `wait_agent` | 等待邮箱更新的宿主工具。树里还有未回答的 `function_call` 时，与代理工具同样处理；否则没有更新会到来，它得到一个普通结果 |
| `list_agents` | 读取 agent 树的宿主工具 |
| 调用方的 `function_call` | 代理工具，见[第 5.8 节](#58-调用方执行的工具) |
| subagent 的 turn 结束 | 向父 agent 发送恰好一条最终消息：最后的文本，或说明停止原因、失败的固定文本。被打断时不发送 |
| 唤醒空闲的父 agent | 指派任务立即开始一个 turn。最终消息只在它的子孙都不再运行、也不再等待 `function_call` 时唤醒它，并一次交给它全部未读消息 |
| 超过并发上限的 `spawn_agent` 和 `followup_task` | 立即得到错误结果。只在等待 `function_call` 的 agent 不计入活跃 |
| HTTP 响应完成的条件 | 树里每个运行中的 turn 都只剩在等外部结果的工具，没有未开始的任务，也没有待唤醒的父 agent；网关放下它们 |
| 放下时还没放入的 `send_message` | 随结果交还，回到邮箱 |
| `response.inject` | 代理返回被注入的结果，turn 继续 |
| `store: false` 加完整重放 | 从重放的 item 为每个 agent 打开对话，再 `resume`，见[第 8.1 节](#81-从公开历史重建) |
| `store: true` | 每个 agent 一个 journal。存下的响应是 agent 树、邮箱和每个 journal 当时的游标；继续请求从该游标分支，失败或重复的继续请求不改变它指向的响应 |
| 自动压缩 | 每个 engine 的历史替换钩子 |
| `agent.agent_name` 归属 | 网关按 engine 给事件打标 |
| 时间上限 | 不设 `yield_at`。官方示例的循环把 `response.incomplete` 当作失败，到时截断会丢掉整棵树的工作；步数、并发和连接的结束限制它 |
| 请求检查 | 检查看到一份包含所有 agent 已解密内容的提示；每个 agent 自己的提示只用于模型请求 |

### 8.1 从公开历史重建

`store: false` 的请求带着完整的公开历史。网关从它为每个 agent 打开一段对话，再 `resume`。
官方指南只规定调用方原样重放完整的输出，包括归属、加密的 reasoning 和托管 item。怎样重建由服务端决定，本文规定如下。

- **重建是纯数据处理。** 历史里的记录不派发模型请求，不运行工具。只有末尾的新输入和之后的 `resume` 能产生新的工作。
- **历史不带权限。** 它由调用方提供。工具按当前调用方重新授权，上限按本次请求重新计数。
- **含义不确定的历史被拒绝。** 它不降级为普通推理。

| 历史里的内容 | 重建出的状态 |
| --- | --- |
| 带 `agent.agent_name` 的 item | 按原有顺序进入该 agent 的对话 |
| 不带归属的输入 | 进入根 agent 的对话 |
| 成功的 `spawn_agent` 调用和结果 | 一个子 agent，父节点是发出调用的 agent |
| `fork_turns: all` | 子 agent 的起点是父 agent 在这次调用之前的对话 |
| `agent_message`，之后还有接收方的输出 | 解密并校验所有者和方向之后，进入接收方的对话 |
| `agent_message`，之后没有接收方的输出 | 还没有进入对话。指派任务的消息是一个待开始的 turn，其余的留在邮箱里 |
| `function_call_output` | 按 `call_id` 归到发出调用的 agent |
| 没有结果的 `function_call` 或 `wait_agent` | 开放的 turn；这个调用有意图、没有结果 |
| 带“未开始”标记的自有调用 | 没有意图的调用，按顺序执行。之后的历史里有同一 ID 的完整 item 时，用它的结果代替标记，位置仍是原来的 step |
| 压缩 item | 替换该 agent 在它之前的历史 |
| agent 最后的输出是最终回复 | 没有开放的 turn |

以下历史被拒绝：重复的 item ID 或调用 ID（“未开始”标记和它之后的完整 item 不算重复）；结果找不到对应的调用；归属指向没有被成功创建的 agent；密文校验失败或方向不符；调用方函数和 `wait_agent` 以外的调用没有结果；既没有新输入、也没有可以继续的 turn。

重建要精确，网关的输出需要满足两条义务：

- **`agent_message` 的位置就是它进入对话的位置。** 消息在被放入接收方的模型请求时输出，也就是 runtime 发出 `input` 事件的时候。响应结束时仍在邮箱里的消息排在最后输出。这样每个 agent 的 item 顺序就是它的对话顺序，重建不需要猜一条消息有没有送达。
- **每个调用的结果都在输出里。** 公开的形式能带完整结果时直接使用。带不下时，网关把完整结果加密，放在调用自己的结果字段里：Responses 的 `mcp_call.output`，Messages 的 `mcp_tool_result` 内容。不增加 item，也不增加字段，所以类型化的官方 SDK 重放时不会丢掉它。
  带不下的情况包括含有图片等非文本部分的结果，现有的 Responses codec 只保留其中的文本。
  官方 Node SDK 7.83.0 和 Python SDK 3.77.0 的输入类型要求 `mcp_call` 带 `server_label`，所以网关总是输出它。
  响应只在剩下的调用都在等外部结果时结束，所以完成的响应里其它调用一定有结果，或带加密的“未开始”标记。重放的历史里它们缺结果就是无效历史：请求被拒绝，工具不重跑。

调用 ID 里带有 turn 的随机数、step 序号和调用在回复里的序号。step 的边界和顺序因此可以从 `mcp_call` 恢复；公开的 item 本身没有这些信息。

重建是确定的：同一段公开历史重建出的上游请求，它的指令、工具和此前的消息与首次发送时相同。有的 provider 把 reasoning 绑定到此前的整段对话，前缀变了，重放的 reasoning 就会被拒绝或丢弃。

历史里含有网关签发的调用 ID、加密结果或 reasoning 封装时，任何请求都先重建，再决定是否在 engine 上运行。所以调用方之后改用 `tool_choice: none`，或运营方移除了工具，对话仍能继续。

加密内容用现有的[部署密钥](../../../apps/bitrouter/src/runtime_crypto.rs)封装，绑定响应的所有者。另一个所有者重放它时校验失败。

- `agent_message` 的密文另外绑定作者和接收方，并带有消息的种类：指派任务、普通消息或最终回复。公开的 `author` 和 `recipient` 与密文不一致时校验失败。
- 携带工具结果的密文另外绑定调用 ID。
- 加密的 reasoning 由网关连同它的来源一起封装，放在原来的 `encrypted_content` 字段里。重放到同一个来源时解开并发送原值，重放到别的来源时去掉。这只用于在 engine 上产生的 reasoning；其它请求里的 reasoning 仍按[文件输入规范](file-inputs.md)处理。
- 不同用途的密文互不通用：一种用途的密文不能在另一种用途下解开。

## 9. 兼容、迁移与流程

- **现有的内联 server tool。** 普通的 Chat、Messages 和 Responses 请求继续支持 MCP、web search、web fetch、advisor、subagent 和 fusion。它们成为无 journal engine 上的宿主工具，配置格式不变。
- **可观察的变化。** Responses 和 Messages 上混合轮不再整轮交还；截断的终止原因改变；同一响应里的只读工具并行执行；非流式响应包含全部 step；没有配置 `max_iterations` 时模型请求的上限从 11 次变为 10 次。MCP 工具一律按有副作用处理，因为 server 给出的标注不可信。这些改动 [协议 codec](protocol-codecs.md) 和本项目的其它页面，需要各自的兼容说明。
- **包策略。** runtime 的包形式在实现完成后决定，实现期间不新增 crates.io 包。之后如果要发布，需要按 [Cargo 包规则](../../repository/README.md#cargo-packages)先合并一个单独的策略 PR。移除 `bitrouter-bro` 不等于授权替换。BRO 退役后网关是唯一的消费者，策略 PR 需要说明为什么应用内模块不能满足需要。
- **BRO 退役。** 它是一个独立的变更：移除应用、[BRO 行为规范](../bro/README.md)、发布配置、更新通道和 skill 里的引用。本文只声明 runtime 不承接 BRO 的本地功能。
- **顺序。** 先取代现有循环并保持无状态行为，再加无状态的 Multi-agent，最后加 journal 和 `store: true`。每一步都带着自己的规范修改和测试，每项功能与它的消费者在同一个变更里落地。

## 10. 验证

实现时本文升级为 `specs/protocol/` 下的独立项目，带 `runtime/<SemVer>` 标识、journal 记录的 schema 和可执行证据：

- 一组一致性向量：给定 journal 或重放的历史，期望的折叠状态和 `resume` 的下一步。向量覆盖[第 5.10 节](#510-恢复)表里的每一行。
- 存储义务的测试：`expected` 不匹配被拒绝；`idempotency_key` 重试不产生第二条记录；barrier 的确认顺序。
- 在每次 `append` 前后注入进程终止，并丢弃还没有被 barrier 覆盖的记录，检查没有副作用被执行两次，也没有被 fenced 的写入方发出模型请求。
- 代理工具的往返：放下、重新打开、重跑，execution ID 不变；只到一部分结果时其余调用继续等。
- 历史替换的不变量：开放部分不自洽的替换被拒绝；排队的 steer 不进入摘要。
- 现有的[循环结束测试](../../../apps/bitrouter/src/gateway/pipeline/server_tools/loop_finish_tests.rs)和拼接器测试迁移到新实现上，作为行为基准。
- [流式工具循环](../streaming-tool-loop/README.md)的行为套件保持通过。
- Multi-agent 带端到端的行为测试，使用官方 SDK 作为客户端。
- 重建的向量：给定公开历史，期望的 agent 树、每个 agent 的对话和开放的 turn；[第 8.1 节](#81-从公开历史重建)列出的每种被拒绝的历史各有一例。
- Chat Completions 的混合轮：没有路由自有的调用被执行，所有调用的结果都来自调用方。
- Responses 和 Messages 的混合轮：已执行的自有调用随输出往返一次之后，模型看到的结果不变。
- 同一段公开历史重建两次，发往上游的请求逐字节相同。
- 用官方 Node 和 Python SDK 原样重放一次含 `mcp_call` 的输出，网关收到的 item 与发出时相同。
- 加密携带的结果：重放后模型看到的结果与首次执行时相同；密文缺失、被改动或换到另一个调用上时请求被拒绝，工具不重跑。
- `agent_message` 的密文：换一个所有者、调换作者和接收方，或把它当作工具结果重放，请求都被拒绝。

## 11. Review 决策清单

已经决定的项移到了[第 1 节](#1-已确定的目标与待决定的范围)，编号不重排。

| # | 问题 | 建议 |
| --- | --- | --- |
| R14 | Anthropic 自己的端点是否接受改写后的 `tool_use` ID。它的当前模型把 thinking 块绑定到此前的 `system`、`tools` 和全部消息（[prefix checks](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks)），文档没有说明改写 ID 是否触发这项检查。 | 在 Anthropic 的模型上启用之前实测：改写 ID 后重放带 thinking 的历史，再继续一轮。被拒绝时，对这类 provider 改为只在面向调用方的一侧换 ID，发往上游时换回原来的。已在 OpenAI（Responses 带加密 reasoning、Chat Completions）和 DeepSeek（两种格式）上验证接受，2027-01-01。 |
