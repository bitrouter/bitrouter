# OSS 托管文件与完整 File Inputs 设计提案

> **Design baseline, superseded by the [managed Files contract](managed-files.md).**
> The resource API, inference references, tenant access and SDK described as
> implementation work below are now implemented. The current contract and
> [file-input rules](file-inputs.md) define shipped behavior and verification;
> the baseline gaps, review questions and implementation sequence below do not
> describe the current code. Live upstream acceptance remains a separate check.
> Design baseline: `e26982ee2bfd47d376653308fb1af5e295dabc55` (2026-12-22).

## 1. 已确定的目标与待决定的范围

用户已经确定：**先 OSS，再 Cloud；Files 第一版支持 PDF、纯文本和图片；先把文件输入做完整**。
用户上传一次后，获得稳定的 BitRouter 文件 ID；随后在多轮请求、多个兼容模型、OpenAI 与 Anthropic 等不同 provider 间复用。
文件在服务重启后仍可使用。复用指文件资源复用，不隐含会话记忆、prompt cache 命中或推理费用减免。

本轮已确认的实现方向：**OSS 保留原件和稳定文件 ID；首版在每次推理时解析引用，使用目标支持的原生内联形式发送。上游 Files 上传、账户副本缓存和远端副本清理后置，不作为首版验收条件。**
“上传一次”是用户到 BitRouter 的上传次数；首版每次推理仍会向选中的上游发送所需文件内容。
核对 DeepSeek 官方 Files API 后，用户再次确认保持纯内联范围：必须先上传解析才能使用的目标/文件组合不纳入首版，不为 DeepSeek PDF 增加上游上传例外。
Files 首版只支持 SQLite 与 PostgreSQL，不支持 MySQL；具体字节存储布局仍待 review。

以下是本文的**建议**，还不是已采纳决定：

- 三种推理入口都可引用托管文件，继续保留协议原生的文件、图片和文档语义。
- 同协议保留已支持的原生选项；跨协议无法准确表达时，排除目标或明确拒绝。
- 通用 async inference、Batch、文件检索、DOCX/XLSX 转换和音视频不纳入本次实现。
- 普通 gateway 先验收；受认证的 caller-addressed Executions 文件引用及双 Core 文件传递作为同一 Files 项目的后续实施切片，具体范围仍待 R9 review。

“完整”在本文中指：三类文件的管理、三协议引用、作用域、跨模型准备、生命周期、故障恢复及客户端验证闭环。
它不表示支持所有上游文件格式、Files API 的所有 purpose，或允许任何文件进入任何模型。
具体 review 项见 [第 15 节](#15-review-决策清单)。

## 2. 当前实现与差距

| 当前事实 | 需要补齐的行为 |
| --- | --- |
| [共享 codec](../../../crates/bitrouter-ai/src/conversion/protocol/responses.rs) 已表达内联、URL 和上游文件引用 | 在做 capability/路由判断前，识别并鉴权解析 BitRouter 托管引用 |
| [gateway](../../../apps/bitrouter/src/gateway/http.rs) 有三协议推理接口，没有 Files 管理接口 | 上传、列表、元信息、下载、删除、过期与 Rust SDK |
| [上游文件引用](../../../apps/bitrouter/src/gateway/pipeline/file_reference.rs) 绑定单 provider，限制多账户 balance，并禁止发送后的 fallback | 托管文件按目标渲染为自包含输入，不引入上游副本；原始 provider ID 继续保留现有规则 |
| [Messages codec](../../../crates/bitrouter-ai/src/conversion/protocol/messages.rs) 拒绝 document 的 context、citations、content source | 对受支持的原生文档属性给出完整、可验证的保存和拒绝规则 |
| 能力判断主要区分 image_input 与 file_input | 增加选中接口的文件格式、引用传输和属性可表达性判断 |
| [Executions](../../protocol/executions/README.md) 拒绝原始 provider file_id | 增加受服务所有权约束的托管文件输入；继续拒绝裸上游对象引用 |

普通 gateway 的本地、鉴权 hook 与 tenancy 执行具有不同的身份来源，不能用一个用户可填写的 owner 字段统一绕过它们。

## 3. 官方语义与首版格式矩阵

官方基线：OpenAI Chat 的文件块只处理 PDF；Responses 接受更多文档类型。Messages 的 document 可处理 PDF 和纯文本；图片使用 image 块。各协议的字段和 URL 支持并不一致。[OpenAI File inputs](https://developers.openai.com/api/docs/guides/file-inputs)、[Anthropic PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support)

| 文件种类 | 首版接受的上传内容 | OpenAI Chat 上游 | OpenAI Responses 上游 | Anthropic Messages 上游 |
| --- | --- | --- | --- | --- |
| PDF | application/pdf；有界结构检查；不做 OCR/页面渲染 | file | input_file | document |
| 纯文本 | 有效 UTF-8，规范化媒体类型 text/plain；可包含 txt/md/csv/json/源码文本 | 不以 file 块发送；不隐式降为普通 text | input_file | document / text source |
| 图片 | PNG、JPEG、WebP、非动画 GIF；有界格式及尺寸检查 | image_url 的内联数据形式 | input_image | image |

说明：

- 表格指具体官方上游，而不是所有使用同一协议的第三方接口。
- 图片必须满足目标的 image_input；文档要求选中接口支持该格式。不能由模型名称、hostname 或接受 HTTP 请求推断能力。
- MIME、文件签名和声明冲突时拒绝；扩展名只是提示。文本原始字节、换行和 BOM 不重写，校验成功后原样保存。
- 对 PDF 做有界容器/头部检查，不承诺完整有效性、解密或内容识别；上游可能进一步拒绝损坏、加密或过大的 PDF。
- 图片检查不自动重编码、裁剪、去动画或剥离元数据。首版拒绝动画、多页图片、SVG、HEIC、压缩包和未知二进制。
- 不在网关自动下载 file_url，也不把任意磁盘路径当成文件引用；现有 URL 直传继续遵循当前契约。
- 文件存储成功不等于任何模型都能读取；推理前还要检查目标格式、请求总量、图像数量和原生属性。

对 PDF 的识别、对图片的尺寸检查和对文本的 UTF-8 校验不建立文件内容可信度；上传内容始终是模型输入数据。
图片格式支持以各目标实测为准，参考 [Anthropic Vision](https://platform.claude.com/docs/en/build-with-claude/vision)。

### 3.1 DeepSeek 的首版边界

DeepSeek 将 PDF 等文档的解析放在 Files 上传阶段，推理时要求引用解析成功后返回的 file_id，不接受这类文档的内联文件内容或 URL。
该能力不能由通用 Chat/Responses 协议支持或 codec 能序列化 file_data 推断出来。[DeepSeek 文件解析](https://api-docs.deepseek.com/guides/document_parsing/)

| DeepSeek 输入 | 纯内联首版处理 |
| --- | --- |
| 图片 | 对已声明且验证过内联图片能力的目标，使用原生图片形式；遵守本地和目标限制 |
| Messages 纯文本文档 | 目标支持时使用 document.source.type=text |
| Chat/Responses 纯文本文档 | 未验证其原生内联文件支持前不承诺兼容，也不自动降为普通文本 |
| PDF 及其他必须先上传解析的文档 | 排除该候选；没有其他合格目标时，在任何上游发送前明确拒绝 |
| DeepSeek 原生 Files 上传、解析、账户文件 ID 管理 | 不在首版范围；不调用其 /files 或 Anthropic-compatible Files endpoint |

图片内联形式和限制见 [DeepSeek Vision](https://api-docs.deepseek.com/guides/vision/)；Files 的 purpose 和兼容接口见 [DeepSeek Files API](https://api-docs.deepseek.com/guides/files_api/)。
本服务自己的文件上传可接受合格 PDF，但“已保存”不等于“可交给 DeepSeek”；也不将 text_recognition/rich_layout_recognition 暴露为首版解析承诺。

## 4. 用户可观察的 API

### 4.1 稳定文件身份

建议 ID：`file_br_<opaque-random-id>`。它唯一标识某一作用域内的一份不可变上传，不编码路径、账户、provider 或摘要。
同一公共 ID 可用于不同兼容 provider；首版没有上游副本 ID，也不把公共 ID 原样发给 provider。
重复上传默认得到不同 ID。不可原地替换内容；需要修改就上传新文件。

`file_br_` 是提议的新保留命名空间。该前缀的 ID 查不到或无权访问时，必须返回 404，不能退回“裸上游 ID”处理。
实施前需覆盖既有第三方 ID 与此前缀冲突的兼容测试，并在发布说明中声明保留规则。
其他裸上游 ID 维持原有账户亲和与拒绝规则，不自动导入为托管文件。

### 4.2 Files 管理

| 操作 | 提议行为 |
| --- | --- |
| POST /v1/files | multipart 上传；完整提交原件与元信息后才返回可引用 ID |
| GET /v1/files | 只列当前 owner 的 active 文件；稳定分页；支持受支持的用途筛选 |
| GET /v1/files/{id} | 元信息，不包含上游账户信息 |
| GET /v1/files/{id}/content | 原始字节；下载使用安全的附件文件名；不触发推理 |
| DELETE /v1/files/{id} | 原子撤销新读取/新引用资格，待活动使用者结束后回收本地原件 |

共享内部服务，HTTP 表示分成两个显式 dialect：

- 未带 `anthropic-version`：OpenAI Files 的 user_data 子集；上传要求 `purpose=user_data`。
- 带一个受支持的 `anthropic-version`：Anthropic stable Files 表示；上传不要求 purpose，内部仍归类 user_data。
- 版本重复、未知，或 dialect 与参数冲突时，在写入前拒绝。身份由服务自身鉴权决定，与 dialect 无关。
- OpenAI file object/list/delete、Anthropic file metadata/list/delete 各自使用对应 SDK 的 schema；不得返回混合对象。
- 两种 dialect 可管理同一 owner 的同一公共 ID。列表 cursor 不能跨 dialect 使用，必须绑定 owner、排序和筛选。
- OpenAI 使用 after/order/limit 与其标准列表表示；Anthropic stable 使用 page/next_page；边界和默认值按实施时锁定的官方 SDK 契约测试确定并记入正式规范。
- `fine-tune`、`batch`、vector stores、代码执行 container_upload 等不在 user_data 子集；明确拒绝，不能承诺已支持。
- Anthropic 旧 Files beta 列表格式首版不支持；请求该 beta 时明确拒绝，避免 SDK 误读 stable 分页。

本地保存的原件允许授权下载；Anthropic 表示中的 `downloadable=true` 是本服务的明确差异。
官方上传的输入文件通常不可下载，不能据此反推 BitRouter 也应丢弃原件。[Anthropic Files API](https://platform.claude.com/docs/en/build-with-claude/files)

上传成功返回 200；元信息和内容返回 200；未完成上传在任何查询接口不可见。
元信息包含 ID、原始展示文件名、规范 MIME、字节数、创建时间和可选过期时间；各 dialect 按其支持字段映射。
文件默认不过期是本文建议，仍受配额约束；支持显式过期，详见第 10 节。

#### 上传幂等与响应丢失

建议两种 dialect 都支持可选 `Idempotency-Key` header（BitRouter 扩展，最大 255 个可打印 ASCII 字符，重复 header 拒绝）。
key 的命名空间是 owner＋POST /v1/files＋dialect，不接受其他 owner 查询；不把此 key 当作认证凭据。
比较指纹包含完整内容摘要、规范 MIME、原始展示名、purpose 和用户提交的过期选项；不比较每次重试重新生成的绝对时间。

- 无 key：内部操作身份仍防止同一次 commit 不明被误重建；调用方另发新上传则是新资源。
- 相同 key 的首个上传取得有界 operation 预留；并发重试收到 409 upload_in_progress，可稍后重试。
- 首次已完成：重试完整读取/验证并计算指纹，但不再发布新原件；相同指纹返回首次 ID 和元信息，不重置 created_at 或 expires_at。
- 不同指纹返回 409 idempotency_conflict。不能只凭文件名或 Content-Length 提前返回旧资源。
- 首次 commit 不明：同一操作查询/恢复，不能据连接断开假定失败。只有明确未发布且无 writer 时，才允许同 key 重新接管上传。
- 首次文件已删除或过期：在 key 记忆期内返回 410 file_gone，不复活资源；使用新 key 才能创建新文件。
- 建议 key 记忆期为首次操作建立后 24 小时；进行中或结果不明的 operation 不因计时到期被回收。期限结束后，同 key 的新调用可以创建新资源。

幂等记录、tombstone 和失败操作占用独立的有界元信息预算；24 小时是待 review 的建议值。
此机制只覆盖用户上传到 BitRouter，与推理请求重试分开；首版不调用上游 Files API。

### 4.3 三协议引用示例

以下 ID、模型名都是设计示例，不代表当前接口已上线。实际模型仍由用户配置。

Responses 的 PDF/纯文本：

```json
{"model":"configured-document-model","input":[{"role":"user","content":[
  {"type":"input_file","file_id":"file_br_document"},
  {"type":"input_text","text":"总结这份材料"}
]}]}
```

Responses 的图片使用 `input_image.file_id`。Messages 的 PDF/文本用 document，图片用 image：

```json
{"model":"configured-vision-model","max_tokens":1024,"messages":[{"role":"user","content":[
  {"type":"document","source":{"type":"file","file_id":"file_br_document"}},
  {"type":"image","source":{"type":"file","file_id":"file_br_image"}},
  {"type":"text","text":"比较报告与图片"}
]}]}
```

Chat 的文档使用 `file.file_id`。这是入口语法；纯文本候选若最终是官方 Chat 上游，必须排除，不能偷偷换成 text。
Chat 官方 image_url 没有 file_id 槽位，建议增加 SDK 可序列化的 BitRouter URI 扩展：

```json
{"model":"configured-vision-model","messages":[{"role":"user","content":[
  {"type":"image_url","image_url":{"url":"bitrouter-file://file_br_image","detail":"auto"}},
  {"type":"text","text":"描述图片"}
]}]}
```

`bitrouter-file://` 只在 Chat 的 image_url.url 中表示托管图片。它不是可访问的网络 URL，不接受 host/path/query 变体或普通文件路径。
在发送上游前必须解析并鉴权，渲染为目标的 image 形式；绝不能原样交给 provider 或通用 URL fetcher。
此扩展不会新增 Chat 的官方图片 file_id 支持。Rust SDK 提供对应 part builder，官方 OpenAI SDK 直接传合法字符串即可。

不合种类的引用在发送前拒绝：例如 document 指向图片、input_image 指向 PDF、该 URI 指向文本。
入口 role 和 tool-result 位置仍按正式 codec 的可表达性检查，不因获得一个托管 ID 而扩大可接受位置。
图片引用不自动携带存储文件名为上游的命名图片属性；原件名只用于 Files 元信息，明确指定的内容属性则按下一节处理。

### 4.4 多轮语义

每次需要该文件上下文的请求可再次携带同一 ID。Chat/Messages 继续由调用方发送所需历史。
Responses 使用现有受授权的 previous_response_id 时，继续遵循原生 continuation 绑定，不能用文件跨模型能力绕过 continuation 的账户/模型限制。
跨模型时可创建新请求并再次附加文件；文件复用不会迁移供应商私有的 conversation、reasoning 或 KV cache。
公共输入历史保留托管 ID 和本次引用属性，每次新的推理重新鉴权解析；不为实现文件复用而额外保存展开的 Base64 或对话正文。
文件删除/过期后，新的请求即使从历史带出同一引用，也会失败；已取得 lease 的本次工作按第 10 节收尾。
已有 execution 的等价重提是查询原执行，不重新解析文件，遵循第 9 节。

## 5. 原生属性与跨协议保真

原件元信息与每次引用的属性分开保存。相同文件可以在两次请求中使用不同 detail、title 或 citations 设置。

| 属性 | 首版建议 | 无法表达时 |
| --- | --- | --- |
| Chat/Responses image detail | 保留已支持枚举及 absent/null 区别，目标必须能表达 | 拒绝该候选 |
| Responses PDF detail | 增加受版本约束的 typed 属性；PDF 专用 | 非兼容目标拒绝，不能丢弃 |
| document title / file filename | 作为引用层展示属性；显式值优先，省略时可用存储名作 PDF/文本默认 | 目标不能表达则拒绝显式属性 |
| Messages document context/citations | 同 Messages 原生路径完整保存；不把 context 混入普通 prompt | 无等价语义的跨协议目标拒绝 |
| Messages source.type=content | 作为原生 document content 保留，限定 Messages 兼容目标；不是上传文件格式 | 不转换成空文档或扁平字符串 |
| 引用输出与流式 citations | 同协议保留原生位置、索引和事件；映射到本次输入文档顺序 | 不伪造其他协议的 citations |

为这些属性增加有边界的共享 typed 表示和 conversion report，不能引入任意 JSON 逃生口。
`context`、`citations` 等属性保留在本次引用上，不修改原件或公共文件身份；它们参与推理请求身份和可表达性检查。
内联是原生传输方式，不意味着统一降为普通 input_text：PDF 仍是 PDF 文件输入，图片仍是图片，纯文本在可表达的目标上保留文档语义。
现有 Messages 版本准入继续先执行；不能因文件支持而放宽新版 API 已拒绝的 role/引用形式。

这部分属于“完整 inputs”的必要 codec 补齐，而不是实现检索或托管工具。[Anthropic Citations](https://platform.claude.com/docs/en/build-with-claude/citations)
PDF detail 的当前原生语义参考 [OpenAI File inputs](https://developers.openai.com/api/docs/guides/file-inputs#pdf-detail-levels)。

## 6. 所有权与授权

文件创建、列表、元信息、下载、删除和每次推理解析都使用服务确认的 owner，调用方不能指定 owner。
公共 ID 是定位符，不是访问凭据。文件名、摘要相同也不授予跨 owner 访问权。

| 部署模式 | 建议 owner | 边界 |
| --- | --- | --- |
| 本地 skip_auth | 持久 installation + local owner | 同一本地实例的本地调用方共享；launch 标签仅用于归因 |
| 普通鉴权 gateway | installation + 鉴权 hook 确认的稳定 user_id | 同一用户的 key 轮换不丢失文件；anonymous 不可访问 |
| tenancy / Executions | installation + tenant + stable principal | 保持现有执行所有权隔离；跨 principal 共享不在首版 |

现有 [CallerContext](../../../apps/bitrouter/src/gateway/caller.rs) 的 local/launch 信息不是多租户授权证明。
为 Files handler 接入与推理一致的鉴权入口；不能依赖只有 generation 请求才会执行的 hook，也不能复制一份更宽松的 key 检查。
若 embedding host 不能提供受信 owner 解析器，Files 不启用；本地模式使用明确的 local owner。

普通 gateway listener 的 `/v1/files` 使用本地/鉴权 hook owner；tenancy inference listener 挂载同一组 `/v1/files` 路径时，只接受其现有 tenant credential，并从已认证 authority 取得 owner。
listener 的服务身份决定授权方式，不能因为请求携带某个 header 就从一种 owner 模式切换到另一种。
两种入口共享存储逻辑但不能互相读取另一种作用域；tenancy 的文件操作权限需要在其版本化权限/发现合同中显式增加。

不允许通过 JSON/header/URL 选择其他用户的 owner。托管 ID 与裸上游 ID 混用时，后者仍按原有规则处理。
读取、分页、下载响应前和推理真正发送前重新检查调用身份的活跃授权、凭据/目标绑定和有效 lease。
文件本身的删除/过期只阻止取得新 lease，不使此前已准入工作的 lease 失效；持有有效 lease 的本次工作可以完成读取、内联准备和已授权的模型发送。
这与调用身份的权限撤销不同：权限撤销仍阻止后续外部操作；已发送工作按原执行的结束/取消规则收尾，不据此重新发起推理。

## 7. 存储与发布事务

建议首版使用现有 SQL 数据库保存元信息和有界字节分块，避免新增必需的对象存储服务或文件系统/数据库双提交。
首版后端范围已确认：仅支持 SQLite 与 PostgreSQL，不支持 MySQL。SQLite 适合本地单实例；PostgreSQL 适合服务部署。
该决定限定 Files 的支持与验收范围，不要求移除仓库其他功能已有的 MySQL 支持；数据库分块的具体存储布局仍待 review。
支持的后端必须具有同等发布、配额和删除保证；不支持时 Files 初始化明确失败，不降为内存存储。

建议应用内部模块：`apps/bitrouter/src/files/`。纯协议类型留在现有 bitrouter-ai，HTTP 客户端留在 bitrouter-sdk；不新增发布 crate。

| 逻辑记录 | 必要字段与约束 |
| --- | --- |
| files | owner、id、不可变内容摘要/MIME/大小、展示名、state、created_at、expires_at、deleted_at |
| file_chunks | owner/file_id、序号、body；唯一分块顺序；总长一致 |
| file_usage | owner 与实例的已发布字节、暂存预留、数量；事务更新，不每次扫描全表 |
| 运行中输入 lease | 任务持有有界内存 permit 与已校验的内联内容；不是持久输入队列，取消/完成后释放 |
| file_operations | owner/dialect 下的用户上传幂等键/请求指纹、本地发布与回收状态，支撑 commit 不明恢复和清理 |

这些是逻辑所有者，不要求一项一个表；实施时合并能共享事务与索引的记录。
本次不设计通用 blob 平台、跨 owner 内容去重或内容索引。
首版不建立 provider_copies、远端上传 intent、认证域副本键或远端删除队列；后续副本优化需要独立 schema 与生命周期设计。

上传顺序：

1. 鉴权、解析 dialect、验证 purpose 和字段，取得有界上传 permit 与配额预留。
2. 流式写入 staged 分块，累计实际大小和摘要；网络等待不能占用长 SQL 事务。
3. 完整读取后验证格式、文件名与期限；严格限制 multipart 重复字段、数量和头部长度。
4. 单个短事务发布 active 文件、最终字节计数、配额和可选幂等结果。
5. commit 明确成功后才返回 ID。commit 不明时按操作身份查询确认，不能盲目重建文件。

部分上传、校验失败、超时、客户端中断均不可见；分块和预留由有界清理回收。
只清理已确认无活跃 writer 的暂存记录；进程重启使用实例所有权/代次恢复，不靠计时猜测。
下载按块流式输出；在开始前验证长度/记录状态。全文件校验或逐块摘要方案须保证发现损坏时不把完整损坏下载声明为成功。
推理读取必须在外部发送前完成本次所需原件的完整性验证。

## 8. 推理解析与原生内联发送

```mermaid
sequenceDiagram
    participant C as Caller
    participant G as OSS Gateway
    participant F as Files Store
    participant P as Selected Provider Account
    C->>G: Upload bytes
    G->>F: Validate + publish immutable file
    G-->>C: file_br_ID
    C->>G: Native inference + file_br_ID
    G->>F: Authorize + acquire immutable descriptor/lease
    G->>G: Check role, format, attributes, target capabilities
    G->>F: Read + verify original bytes under lease
    G->>G: Render native inline content + check serialized budget
    G->>P: Send one admitted inference with self-contained input
    P-->>C: Native response through gateway
```

### 8.1 解析必须早于候选判断，内联必须早于实际发送

先把授权的托管引用解析为不可伪造的内部 descriptor：owner、公共 ID、内容版本/摘要、MIME、大小和本次引用属性。
由它计算 image/file 能力和字节预算，而不是把未知的 file_id 一律视为 application/octet-stream。
descriptor 不能由 JSON 反序列化直接构造，也不能因 hook 写入相似字段而获得授权。

候选经 role、格式、属性、provider policy 和预算筛选后，绑定实际的 endpoint 与认证域，再渲染该目标的内联输入。
最终 send gate 重新验证绑定；候选/账户改变必须重新校验目标可表达性和预算。不得向所有候选或未获授权的 provider 预先发送文件。
任何能改变 prompt 的 hook 之后，必须重新解析新增引用、校验已移除引用并更新 budget/lease；不能沿用过期证明。

### 8.2 三类文件的发送规则

| 内容 | 合格目标的模型输入 | 不允许的隐式替代 |
| --- | --- | --- |
| PDF | Chat/Responses 的 file_data，或 Messages 的 base64 document source；保留可表达的引用属性 | 提取成普通文本、转为 RAG 片段、丢弃页面视觉语义 |
| 纯文本 | Responses 的内联 input_file，或 Messages 的 text document source | 给官方 Chat 发送不支持的 text file，或自动降为普通 message text |
| 图片 | Chat image_url data URL、Responses input_image data URL、Messages base64 image source | 作为普通文档/文字发送，或生成公开下载链接 |

这些是协议原生形式，具体 provider/模型仍须声明对应能力和限制。上传文件的公共 ID 不出现在模型输入中。
不同请求可以选择不同兼容模型或账户，不需要迁移上游文件对象；原生 continuation 的模型/账户绑定仍优先于文件的可移植性。
同一公共文件在一次请求中可共用一个已验证的读取快照，但出现多次仍按实际渲染量计入预算。两次独立上传是独立资源，删除其中一个不影响另一个。
请求完成后释放临时字节与 lease；不把展开内容写成第二份文件、默认对话历史或持久账户缓存。

### 8.3 预算不足与重试

读取前预估原件量和 base64 膨胀，序列化前验证内存许可，序列化后核对真实总字节；所有准备受原请求 deadline 约束。
没有可表达的内联目标或超过任何本地/目标预算时，明确拒绝，不能静默调用上游 Files API、生成公开 URL 或改变文件语义。
因此“可保存的文件”不保证能通过每个模型或每条远端路由；较小的目标限制会使该候选不可用。
候选能力必须细化到文件种类与传输方式；只支持 uploaded_reference 的文档能力不满足首版 inline 要求。DeepSeek PDF 是此拒绝规则的首个必须覆盖用例，不能仅按 provider 名添加绕行分支。

准备失败发生在模型发送前，不产生推理调用；原件完整性不明时不得发送部分内容。
推理一旦发送，其结果不明时不因为文件读取、断线或本地清理而自动重发。仅有明确未受理证明时，才能按现有策略切换合格候选。
文件可移植性不会扩大既有 retry/fallback 权限，也不保证 provider-side exactly-once。

### 8.4 后续扩展：上游上传与副本缓存

上游文件副本可在后续减少重复传输、支持超出内联边界的目标，或新增必须上传解析的 provider 文档能力；因此它不仅是性能优化，也可能是能力扩展。
这些能力不是首版的隐藏 fallback，也不影响 F1–F5 完成。用户已确认 DeepSeek PDF 保持范围外，不因该 provider 的限制扩大本轮实现。
后续单独设计：OpenAI/Anthropic 上传与删除适配器、owner/公共上传 ID/目标认证域绑定、账户/凭据轮换、并发准备、上游失效、上传结果不明与清理。
副本不得改变公共文件 ID、所有权或原件；跨 owner、两次独立上传和不同上游对象域不共享同一个可独立删除的资源。
将来采用此优化时，需要重新 review schema、配额、原生属性和错误语义，再增加相应验收；本轮不预建空表或远端操作状态机。

### 8.5 参考实现与采用边界

agentic-api 在 `3f2ae69e5d21419d8ff75b611bf6b9095bcc79dd` 的 Responses 路径中，解析本地文件引用，将文本展开为普通 input_text、图片展开为 Base64，并在公共历史保留引用。
该实现说明“用户上传一次”可以由本地存储和请求时展开完成，不要求调用上游 Files API。[输入转换](https://github.com/vllm-project/agentic-api/blob/3f2ae69e5d21419d8ff75b611bf6b9095bcc79dd/crates/agentic-server-core/src/types/io/input/content.rs)、[多轮引用测试](https://github.com/vllm-project/agentic-api/blob/3f2ae69e5d21419d8ff75b611bf6b9095bcc79dd/crates/agentic-server/tests/file_id_reference_replay_test.rs#L492)

本方案采用这条资源复用思路，同时保留三协议与原生文档语义的范围：不把 PDF 降为文字检索，也不把纯文本文档默认展开为普通 message text。
agentic-api 的 PDF 提取属于 file-search ingestion，不能作为原生 PDF 输入的验收替代。[PDF 提取实现](https://github.com/vllm-project/agentic-api/blob/3f2ae69e5d21419d8ff75b611bf6b9095bcc79dd/crates/agentic-server-core/src/tool/file_search/ingest.rs#L112)

## 9. Executions 与未来 Cloud 接入

Executions 是 OSS Core 内可选启用的执行服务，不是 Cloud 专属进程。普通本地 gateway 默认直接调用配置的 provider；启用 tenancy 后，同一 Core 进程可提供受认证的 `/v1beta/executions/{id}` 接口，无需第二个 Core。
当前该模式默认关闭，启用还需要 authenticated inference、control listener 和显式 `control:tenancy` 操作员权限；以 [tenancy 部署约束](../tenancy/README.md#deployment-and-ownership) 为准。
第 9.1 节仅讨论外层 gateway 选择远端 Executions provider 的额外拓扑；本地 Files 的普通使用不以双 Core 为前提。Executions 接入也不等同于本次新增 async inference。

当前 beta.4 将裸 provider file references 拒绝为 unsupported_input，原因是它们能访问共享上游账户内的对象。
本方案不删除该检查。增加一个独立分支：仅对本实例 Files 服务在当前 execution owner 下鉴权成功的托管引用，生成受信 descriptor。
任何非托管 ID、未知托管 ID、其他 owner 的 ID 和自造 manifest 均不能通过这个分支。

建议执行准备过程：

1. 先按现有合同鉴权，并查询 execution ID 是否已经建立；使用提交原文/选项身份比较等价性，不为重复提交重新读取文件。
2. 相同身份的重复请求返回原执行的状态/receipt；文件后来删除、过期或配置变化不把它变成新推理。不同身份仍冲突，当前读取授权仍需通过。
3. **仅首次准入**对当前文件状态、owner、版本和预算做预检；有界内联快照准备后，重新检查文件状态，将不可变 metadata manifest 与 execution 的准入身份原子提交，任务持有对应内存 lease。
4. 实现选择：首次准入前完成有界读取和 digest 校验，在 RAM 中持有内联快照；claim 事务重新验证原件仍 active 且 descriptor 一致，并原子保存私有 metadata manifest。不是将展开输入持久化。重复 PUT 在准备前返回原 claim，不重新读取、渲染或建 manifest。实际发送使用同一 authority 撤销 gate。
5. lease 是运行任务持有的有界内存 permit，而不是可恢复的 SQL 输入队列。准入后删除可以立即回收 DB 原件，活动任务仍拥有已准备的快照；崩溃后只恢复原执行事实，不重新准备或推理。该选择避免引入 async inference 的输入恢复承诺。
5. 回执只记录必要的内容 commitment 和准备失败事实；不包含原始文件、账户秘密或多余对话正文。
6. output retrieval 仍不读取文件或启动模型；取消使用现有执行取消语义，不能把停止准备内联输入误报为已取消上游模型。

该变更需要更新 [Executions 协议](../../protocol/executions/README.md) 的文件准入、身份及错误合同，并按其版本规则决定新 beta；不在本草稿中假定 beta.4 可以静默放宽。
旧客户端不使用新引用时保持原有行为。新客户端先检查服务能力/版本；旧服务必须明确拒绝托管 ID，不能把它交给上游。

### 9.1 双 Core 的自包含输入传递

这是待 R9 review 的 OSS 实施范围，不以 Cloud 数据库或隐式共享目录完成：

1. 外层 gateway 鉴权解析自己的托管引用，冻结文件 manifest，并选中一个 remote Executions 目标。
2. 按内层接受的提交协议，将引用转换为原生内联 PDF/文档/图片；保留原生属性，并在发送前检查内层 wire limit 和整条路径的可表达性。
3. 使用既有 tenant credential 提交 execution；内层按现有原生输入与执行权限检查，不收到外层公共文件 ID，也不取得外层 owner/manifest 的授权能力。
4. 外层冻结远端提交身份、目标绑定与 execution ID；用户可见的外层身份继续绑定原公共文件。不得因后续文件删除或路由变化改变同一 execution 的提交内容。
5. 不明远端准入先查询原 execution ID；不能通过重新读取、改变内联内容或新建 execution 来“修复”不明结果。文件 lease 与已冻结 manifest 按实际执行恢复流程释放。

首版不调用内层 `/v1/files`，不创建外部 ID → 内层文件 ID 的持久映射，也不承担内层托管文件的上传、去重和删除义务。
自包含传递受同一请求总 deadline；不使用公开 URL 中转，不向所有内层目标预先发送内容。
当前 Executions 的 16 MiB 提交 body 上限在内联 Base64 后仍生效：本地可保存的较大文件可能无法经过此目标，必须在发送前排除或明确拒绝。
跨层恢复、循环路由和内联内存/传递字节预算在正式合同中给出硬上限，未验证前不声明支持任意层数。
首版验收限定一层外 gateway＋一层 inner Core；其他拓扑只有在单独验证后才能开放。

后续若需要突破内联传递成本或限制，再单独设计受授权的 inner Core 文件导入、引用映射与生命周期；它和 provider 文件副本都是后续优化，不作为本节首版的隐含依赖。

Cloud 后续可拥有外部用户文件 API，在自身鉴权和冻结 manifest 后，按上述路径发送内联输入；无需 inner Core 访问 Cloud 数据库。
此时外层职责可以由 Cloud 业务服务承担，不要求 Cloud 前面另部署一个 OSS gateway；双 OSS Core 是用于验证传递合同的测试拓扑。
Cloud 用户不能选择 inner owner；切换 inner Core 或 provider 时重新校验目标的协议/大小/属性限制，不迁移上游文件 ID。
Cloud 的配额、计费、公开域名和部署不属于本次变更；Files 验收不依赖付费上游或 Cloud 在线服务。

## 10. 删除、过期与活动引用

本方案建议将“对新使用不可见”与“本地原件物理回收完成”分开。

- DELETE/过期与新 lease 获取串行化：撤销先提交则新请求 404；lease 先提交则已准入工作可完成。
- 正在读取和准备内联输入的工作也是活动 lease。删除发生在已准入准备过程中时，原件只供该次工作使用，不能重新发布为 active。
- 删除不自动取消已发送推理，也不能承诺撤回 provider 已读取的数据。需要取消时使用相应执行的 cancel。
- active 记录删除后，新列表、元信息、下载和推理引用都不可见；不得仅依赖 UI 隐藏。
- 重复删除自己持有的 tombstone 返回同样成功；不存在或他人文件返回 404；不得透露其他 owner 的存在性。
- 实现先完整准备快照，准入事务再校验；故删除可回收 SQL 原件。运行中的内存 lease 随实际任务结束释放，不因 TTL 到期而提前释放。
- 本地回收失败保留可重试状态；首版不创建托管上游副本，因此没有上游副本删除队列。
- DELETE 的成功表示本服务的逻辑撤销成功，不表示撤回已作为推理请求发送给 provider 的内容，也不改变其保留政策。
- 数据库备份和 provider 自身保留政策是独立边界；包含 tombstone 的备份恢复必须保留撤销状态。早于删除的快照无法自行获知后续删除，限制见第 12 节。

显式 expires_after 建议以 created_at 为锚，上传时冻结 expires_at；一旦过期，对新操作等同删除。
默认不过期、显式过期的最小/最大值和 lease 清理周期见 review 项。清理 worker 属于文件生命周期维护，不是 async inference。

## 11. 限额、错误与资源边界

以下数值为**建议默认值**，不是现有配置或已批准容量：

| 预算 | 建议起点 | 理由 |
| --- | --- | --- |
| 单个 PDF | 32 MiB | 有界保存；不等于所有模型可处理同样大小 |
| 单个纯文本 | 4 MiB | UTF-8 检查有界；上下文窗口仍可能更小 |
| 单个图片 | 20 MiB | 每个上游还需自己的尺寸、编码和请求限制 |
| 单次推理引用数 | 16，按出现次数另计展开量 | 重复 ID 不能绕过 token/序列化预算 |
| 单次推理引用原件总量 | 32 MiB，按引用出现次数累计 | 公共 ID 很短也不能形成无限内部读取/传输 |
| owner 原件配额 | 1 GiB，含暂存预留及待回收字节 | 删除后实际回收前不虚增可用容量 |
| 实例原件配额 | 4 GiB，另检查磁盘下限 | 防止多 owner 聚合超额 |
| 活跃上传 | 实例 4；owner 2 | 上传与模型并发分别计数 |
| 文件准备总时限 | 60 秒，且受原请求更短 deadline 限制 | 包括排队、读取、完整性检查与内联渲染 |

还必须限制：文件数量、chunk/表单字段长度、下载并发、并发解析/渲染、清理积压和全量内联内存。
本地原件 quota 与每次推理的读取/序列化/出站预算分开；换模型、重复引用和失败重试都不能绕过本次预算。
Files 上传 endpoint 使用专门的流式 multipart 限额及小幅表单开销 allowance，不扩大其他 endpoint 的默认 body limit。
保留 48 MiB 普通推理 JSON ingress 与 16 MiB Executions 提交 body ceiling。本实例可从小引用中读取原件，但不能据此跳过内部预算。
上表另设引用原件总量；开始内联前还要计算 base64 膨胀、JSON 和多次引用的真实总量，检查独立的内联内存/出站 byte budget 和目标限制。
引用与内联分别计量；16 MiB wire ceiling 不等于本地原件总量，但跨 Core 时内联后的完整提交确实必须小于该 ceiling。
超出内联能力的文件可以保存在 Files 中，但首版对相应推理目标明确拒绝，不自动改走远端文件上传。
任何预算不足都在模型发送前拒绝；内部内联/传递预算和媒体像素限制必须在正式配置中给出硬边界。

| 条件 | HTTP / 稳定内部类别 | 是否可发送模型 |
| --- | --- | --- |
| 未认证 / 缺少可用 owner | 401 | 否 |
| 已认证但当前操作未获授权 | 403 | 否 |
| ID 不存在、已删、过期、跨 owner | 404 file_not_found | 否 |
| 冲突 payload、种类不匹配、格式错误 | 400 invalid_file_input | 否 |
| 文件/总展开量超过限制 | 413 file_too_large | 否 |
| 文件上传 MIME 不支持 | 415 unsupported_file_type | 否 |
| 并发/配额超限 | 429 file_capacity_exceeded | 否 |
| 原件损坏或读取不可确认 | 503 file_unavailable | 否 |
| 没有可表达的模型目标 | 400 model_conversion_incompatible | 否 |
| 本地文件准备失败/超时 | 503 file_unavailable / 504 file_preparation_timeout | 否，未发送模型 |

Files dialect 错误使用各自的原生 envelope；上表的类别由 SDK 映射，不塞入混合 envelope。
Executions 将预准入错误映射到其正式 rejection；准入后的准备失败写入同一执行终态，不伪造 provider token 用量。
不把文件正文、base64、下载地址参数、上游 ID、敏感文件名写入普通日志。Full capture 与导出必须有明确 opt-in 和现有脱敏规则。

## 12. 配置、持久化与升级

建议 `files` 配置块集中声明开关、后端支持、预算、过期和准备策略；普通本地默认启用还是显式启用需 review。
使用既有 installation、数据库及 credential 生命周期，不增加独立守护进程或新发布包。
配置 schema、CLI help、Rust SDK、docs 与 skills/bitrouter 必须同一实现变更更新；不在本设计提交中伪装成已支持功能。

schema 升级使用既有版本化机制与独占 writer 规则：旧 writer 退出后迁移、审计暂存和配额投影，成功才启用 Files。
升级不导入裸 provider IDs，不回填历史对话，也不扫描用户目录。
回滚前停止新上传与引用并排空活动准备；旧二进制不能写入不认识的新 store 格式。通过明确兼容格式或迁移前备份恢复，不删除文件表“修复”启动。

备份需要同时包含原件分块、manifest、tombstone、配额、上传幂等记录和 installation 身份；首版没有 provider 副本映射需要恢复。
只承诺恢复到所选备份时间点的状态；本方案没有另建备份之外的删除日志，不能承诺恢复一个旧快照后仍自动记得快照之后的删除。
恢复流程默认暂停 Files 对外服务，由操作者核对恢复点、补入可取得的后续撤销记录并明确重新启用；缺失后续记录时必须明确这是旧时间点恢复。
若产品要求任何旧快照恢复后都不能复活后来删除的文件，需要另行设计外置删除日志及其备份/可用性边界，不把这一保证藏在普通 SQL 恢复里。
不同实例恢复同一备份不能并发领取同一持久上传/回收操作；所有权丢失必须停止新文件发布和推理发送。

## 13. 实施切片与验收

用户已授权按以下顺序逐步实施与端到端验收；每一切片通过前，不声明其后的能力已经可用。

| 切片 | 可审查产物 | 必须通过的验收 |
| --- | --- | --- |
| F1 文件资源 | owner/DB 原件、双 dialect API、quota、删除/过期、Rust client | 重启仍可读；部分上传不可见；跨 owner 不可读；官方 SDK 上传/列表/删除 |
| F2 三协议输入 | descriptor、Chat 图片 URI、格式矩阵、原生属性和 conversion reports | 每种格式/入口/目标的正反例；context/citations/detail 不丢失 |
| F3 原生内联发送 | 有界读取/渲染、内存与出站预算、跨模型/账户发送 | 上游收到正确的自包含输入，无公共文件 ID；无上游 Files 请求；超限或必须上传解析的目标在发送前拒绝 |
| F4 执行集成 | Executions version/manifest/authority/取消与双 Core 内联传递 | 只允许受权托管引用；裸 provider ID 保持拒绝；同 ID 重提不重新读取或推理 |
| F5 使用闭环 | 用户指南、CLI/skill、生成 schema、release/migration notes | 官方 SDK 三协议、Rust SDK、重启和离线故障矩阵完整通过 |

F1–F5 全部验收后，才称 OSS Files input 首版完整。F1 单独合入不代表跨 provider 推理已支持。
上游 Files 上传、账户副本缓存、远端导入和副本清理不属于 F1–F5，不阻塞本轮 Files 完整闭环。
async inference 不作为 F1–F5 的依赖；只为未来任务保留文件 lease/manifest 的所有权接入点，不先建任务队列。
Cloud 实施从 F4/F5 的最终已合并版本开始，按精确 OSS SHA 升级；不把未合入分支当公共依赖。

### 可执行验证计划

不以文档自身断言或镜像实现的快照替代行为验证。后续实现至少提供以下测试：

1. **资源与配额**：chunked 上传、中断、恶意表单、重复字段、并发预留、数据库 commit 不明、磁盘不足、重启清理，均验证可见性与计数。
2. **隔离**：本地 launch 不创建 owner；anonymous/伪 owner/其他 principal/撤销凭据不能读、列或触发上传；404 不泄漏存在性。
3. **协议矩阵**：PDF/文本/四类图片 × 三入口 × 三目标；原生 detail、title、context、citations、content source 的保存/拒绝及 SSE 原生输出。
4. **Chat 图片**：官方 SDK 能序列化自定义 URI；其他 URI 形式和错误种类拒绝；上游收到原生图片而非自定义 URL。
5. **原生发送**：换模型/账户时重新检查能力和预算；文本保留文档语义，PDF 保留文件/视觉输入，图片使用原生图片形式；裸 ID 不改变；没有向任何 provider Files endpoint 或未选目标发送内容的调用。覆盖 DeepSeek PDF 在发送前被排除/拒绝，不能因 flat file 语法可编码而错误准入。
6. **并发与恢复**：用户上传 key 重试/冲突/已删重放、响应丢失、commit 不明、并发读取/渲染和内存耗尽都有有界结果；不明推理不会重发；无重复持久化展开内容。
7. **生命周期**：删除与 acquire/read/render/send 各阶段竞争；已准入工作收尾，新操作拒绝，本地回收失败不复活资源；备份恢复保持 tombstone。
8. **真实客户端**：使用锁定的官方 OpenAI/Anthropic SDK，针对本地 Rust HTTP provider fixture 跑上传、两轮引用、换模型/换 provider、下载、删除。
9. **执行边界**：两个真实本地 Core 进程；直接 managed 引用的 owner 校验、跨 Core 原生内联传递及 16 MiB 边界、无内层文件上传、取消、文件已删后的等价 PUT、manifest 身份冲突、版本协商及裸 provider ID 的负例。
10. **构建与存储**：SQLite 与 PostgreSQL 的迁移和恢复；MySQL 不在 Files 首版支持范围；所支持 gateway build profile、Rust SDK consumer、schema 和仓库检查。

验证用例不要求付费 API；真实上游 live smoke 另外列出模型、文件、预算与授权后执行，不能以 fixture 成功宣称线上供应商已验证。

## 14. 取舍与未纳入本次的能力

| 方案 | 为什么本提案不采用 |
| --- | --- |
| 只代理某一家 /v1/files | 公共 ID 被单一账户锁住，不能满足跨 provider 复用 |
| 只存上游 ID、不存原件 | 不能为其他 provider/账户准备输入，副本丢失后无法修复 |
| 全部读取为普通文本 | 破坏图片、PDF 视觉与文档引用语义 |
| 上传时广播到全部 provider | 未选目标接收数据，并产生不必要副本、费用与清理义务 |
| 首版同时实现上游文件副本缓存 | 用户已确认先以内联完成复用；账户副本和远端清理可独立后置 |
| 新建通用对象存储服务 | 首版可用同一 DB 完成原子可见性；对象存储可作为后续后端 |
| 同时实现 async/Batch/RAG | 它们有独立任务/调度/索引合同，会模糊本次 Files 验收 |

后续 async 任务应在准入时取得同样的不可变 manifest 与 lease；未来任务输入保存不要求默认存储所有对话。
上传一次不承诺只支付一次 input token，也不承诺跨模型共享 cache。

## 15. Review 决策清单

已确定项不再请求重复批准：OSS 优先；PDF＋纯文本＋图片；目标是文件输入完整闭环。
**R1 已确认：保留本地原件，首版使用原生内联发送；上游上传和账户副本缓存后置。DeepSeek PDF 等必须上传解析的能力保持范围外，不增加例外。** 用户随后已授权开始逐步实现与端到端验收。
**R4 后端范围已确认：Files 首版仅支持 SQLite 与 PostgreSQL，不支持 MySQL。DB 分块的具体布局仍待 review。**
以下表格保留 R1 与 R4 后端范围的决策记录，其余项仍待 review；review 后再修改正式合同和实施。

| 编号 | 决策项 | 已确认方案 / 待 review 建议 | 主要代价 |
| --- | --- | --- | --- |
| R1（已确认） | 首版文件发送策略 | 原件持久化＋统一 ID＋纯原生内联；DeepSeek PDF 不加上传例外；副本扩展后置 | 每次推理仍传输内容，受内联大小及目标能力限制 |
| R2 | 首版原生保真范围 | 纳入 PDF/image detail、Messages title/context/citations/content source；跨协议不丢失 | codec 与流式兼容验证增加 |
| R3 | Chat 托管图片引用 | bitrouter-file:// URI 扩展，官方 SDK 可直接序列化 | 是网关扩展，不是官方 Chat 原生字段 |
| R4（后端范围已确认） | 存储后端与布局 | 仅 SQLite＋PostgreSQL；MySQL 不支持；DB 分块布局仍待 review | 大文件会扩大 DB、备份和迁移成本 |
| R5 | 原件默认保留期 | 不默认过期，受配额约束；显式期限建议 1 小时–30 天 | 用户需要主动管理配额 |
| R6 | Files 兼容层 | OpenAI user_data 子集＋Anthropic stable 双 dialect；暂不支持旧 Files beta | SDK 版本与分页必须锁定验证 |
| R7 | owner 隔离 | 本地共享；鉴权 user；Executions principal 隔离 | tenancy 用户间共享留待后续授权模型 |
| R8 | 限额与启用方式 | 第 11 节数值、24 小时上传幂等期待确认；本地启用，认证 host 必须提供 owner resolver | 新配置、内存和磁盘压力需要基准验证 |
| R9 | 本次是否涵盖 Executions 与双 Core 内联传递 | 纳入 F4 和第 9.1 节，作为后续 Cloud 的实际接入门槛；不导入内层文件资源 | 需要协议版本、输入身份和双 Core 大小边界验证 |
| R10 | async inference 是否同步实现 | 不纳入本次 Files；另立设计，不预设其崩溃恢复承诺 | 本阶段仍需保持推理连接或使用已有执行接口 |

下一轮 Review 优先看 R2、R3、R9；R1 的边界与取舍已记录在第 8 节，无需重复确认。
实现与本地端到端验收已经授权；发布、付费上游测试和合并规范 PR 仍不在本次授权中。

实施选择：Files 先显式 `files.enabled: true` 启用，默认关闭，让既有 SQLite/PostgreSQL 部署按需启用。Anthropic stable 上传使用 `expires_in_seconds`；首版保留 1 小时至 30 天的共同期限子集。

实施协议版本：Executions beta.5、Control beta.3、service-api beta.7。旧持久执行 beta.4 的私有 attempts 格式保留读取；旧 live 请求拒绝。新增权限不自动授予已有凭证。
