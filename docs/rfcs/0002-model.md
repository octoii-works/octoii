# RFC-0002 · Model、Provider 与 Responses 语义

**Approved · 2026-12-27 · [系列索引](0000-architecture.md)**

应用通过 ModelRef 选择模型。官方库默认支持 HTTP，Thread 通过 model Effect 发出请求，通过 Input.model_event 接收带 Ticket 的规范化模型流。对话与摘要共用同一接口。

## 模型引用、定义和运行选项

| 对象 | 字段及职责 |
|---|---|
| ModelRef | provider 和 id。配置简写为 provider/model，按第一个斜杠切分，保留模型 ID 内部的斜杠 |
| ProviderDefinition | id、可选 name、protocol、baseUrl、可选非敏感 headers 和 models。HTTP 端点由预设或显式配置解析 |
| ModelDefinition | 所属 Provider 内唯一的 id、可选展示 name、可选 protocol、contextWindow、可选 maxOutputTokens、input、tools 和 reasoning。contextWindow 是唯一必填容量，maxOutputTokens 表示模型支持的最大输出 Token 数。可选 pricing 提供估价单价 |
| ModelOptions | 本次请求的推理强度与输出上限，不含温度等采样参数。选项变化不改变 ModelRef |

Provider 和模型定义均为纯数据，不要求手动版本号。官方库按 [RFC-0006](0006-host.md#provider-预设与模型来源) 内置少量主流 Provider 连接预设，不随发行包内置静态模型清单。按 (provider, id) 精确解析配置或宿主提供的模型定义。Thread 只保存当前选择、请求恢复所需的无凭据声明及来源信息，不复制完整目录。身份匹配不代表目标端点或运行时实现可信。

### ModelOptions

每个逻辑请求只有两个可选生成参数。用户配置只暴露 reasoning，SDK 可为单次请求指定两项。

| 字段 | 语义 |
|---|---|
| reasoning | 省略或 null 沿用模型默认行为。off 显式关闭推理。其余等级为 minimal、low、medium、high、xhigh、max |
| maxOutputTokens | SDK 为本次请求指定的正整数上限。不得超过已声明的模型输出能力。缺省时按[上下文预算](0005-context.md#预算与触发)确定实际发送值或省略 |

ModelDefinition.reasoning 描述模型能力，ModelOptions.reasoning 选择本次使用的等级。适配器根据目标模型和协议映射等级，必要时转换为推理预算。显式选项无法满足时报告能力错误，不静默降级或忽略。工具选择由内核按请求用途决定。ModelOptions 不提供任意 Provider 参数透传。

模型级 maxOutputTokens 声明容量，单次选项表达调用者的限制。显式值超过模型能力或协议无法表达时，在派发前报告错误。首次提交请求时固定生效选项及实际发送的输出上限（含省略状态），保留缺省与显式关闭的区别。原样重试和恢复沿用该快照，不重新合并配置。动态修改从下一个逻辑请求生效。

## 默认 HTTP 与外部实现

- 官方库内置三种 HTTP 协议，分别为 OpenAI Responses（responses）、OpenAI Chat Completions（completions）和 Anthropic Messages（messages）。适配器负责请求编码、HTTP 请求构造、SSE 与非流式解码、错误分类及 Usage 映射。每个 HTTP 模型按 ModelDefinition.protocol → ProviderDefinition.protocol → responses 选择协议。Provider 默认值来自预设或显式配置。显式指定但不支持的协议应报错，不能静默回退。请求重试沿用已选协议。
- 原生 CLI 和 SDK 默认使用 Zig std.http。嵌入者可以替换传输，浏览器由宿主桥接 Fetch，WASI 由宿主提供网络。Thread 不直接打开连接，所有宿主共享模型投影与准入规则。
- 外部 Provider 可直接实现规范化请求与响应接口，无需模拟 HTTP。外部注册不占用内置协议枚举值。宿主负责标识实际来源并核对实现兼容性。
- [宿主认证](0006-host.md#provider-认证与凭据)只在核对目标端点后注入。凭据来源与请求认证方式独立，Thread 不负责存储、选择或刷新凭据。凭据、敏感请求头和环境变量值不进入 Thread、Segment、Execution、脚本或公开 Event。HTTP 字节、SSE 帧及供应商会话句柄不属于 Thread 协议。

## Message 与内容块

[Entry](0004-storage.md#entry) 保存 id、timestamp 及适用的 turn 和 requestId。type 为 message 时，嵌套的 message 保存角色及对话内容。Provider 按角色投影，不将记录元数据拼入提示词。所有文本输入统一为内容数组，便捷接口可接受字符串。以下为语义类型，字段编码与可选元数据以最终 wire 规范为准。

| role | 内容与字段 |
|---|---|
| system | 基础 content、有序 sections、toolsAdded、toolsRemoved。保存模型当时可见的系统声明 |
| user | 有序 Content，包含文本与图片。受理身份和 RequestId 属于外层记录 |
| assistant | 来源 ModelRef、一次响应按原序排列的 AssistantContent、stopReason、可选 usage |
| tool_result | callId、工具名、Content、可选 details、diagnostics 和 usage、status（completed、failed、cancelled、interrupted） |

User 和 ToolResult 共用 Content = text 或 image。AssistantContent = text、reasoning 或 tool_call。保留同类块重复出现和交错顺序。推理仅使用提供方允许展示的内容或摘要。ToolCall 使用内部 CallId、名称和模型声明的原始 JSON 参数。前置钩子替换的实际参数保存在执行记录中，不改写 AssistantMessage。图片以 Blob 引用、MIME 和尺寸表达。ToolResultMessage 按[最终交付内容](0003-tools.md#结果交付与后置钩子)投影，status 和 usage 沿用真实结果。content 表达模型可见内容，details 用于展示，diagnostics 保存诊断，usage 记录工具自身用量。默认不复制 structuredOutput 到长期消息，模型适配器不发送 UI 详情。

### SystemMessage

SystemMessage 记录对话模型在请求边界看到的系统说明和工具声明。Thread 的显式偏好由 [State.config](0004-storage.md#配置快照) 保存。系统声明按以下规则生成。

1. **选择基线。** 从最近一次已发布的 compaction 记录之后开始读取 system 消息。没有摘要时从历史起点读取。即使保留的对话后缀包含更早的 system，也不再应用。物理换段不重置基线。
2. **首次请求。** 该范围内还没有 system 时，准备下一次正常对话请求才生成完整基线，包含基础 content、全部非空 sections 和当前可见的完整工具声明。即使内容与压缩前完全相同，也须建立一次新基线。通过[指令与技能发现](0005-context.md#发现协议)取得当前 env 的适用材料后再冻结本次声明。压缩、摘要请求、单独改配置、恢复和预算预演都不提前写入。
3. **后续请求。** 已有基线时只追加变化的内容。content 追加指令，sections 按稳定名称替换、增加或以 null 移除，toolsRemoved 按 name 移除，toolsAdded 按 name 新增或整体替换同名定义。仅工具建议变化时只更新 guidelines。[替换执行环境](0006-host.md#替换执行环境)后按新环境重新计算 environment、instructions、skills、工具及其建议，下一次请求移除已失效的声明。没有变化则省略该条消息。
4. **提交与重试。** 新基线或差量与请求快照、输入消费和 cutoff 在同一 Commit 发布。确认后才派发请求。崩溃恢复或原样重试时复用冻结声明，不依据当前配置重新生成，也不重复追加。若已提交的对话请求依赖的声明缺失，按存储损坏处理。

基线在[请求投影](0005-context.md#一次请求如何构建)中置于摘要和保留消息之前，不移动磁盘记录。后续差量在支持位置更新的协议中保持原位置，否则顺序折叠为当前前置声明。完整基线与差量都可复用[通用 Blob](0004-storage.md#blob-与工具输出)。

顶层只声明 [ToolDefinition](0003-tools.md#tooldefinition) 中可直接调用且当前启用的工具。外部工具仅通过 Code Mode 发现。SystemMessage 只携带[目录摘要](0003-tools.md#目录注入)，不包含脚本重放用的完整外部目录、宿主函数、连接或凭据。恢复仍须核对当前能力，已保存的声明不能授予执行权。

### 消息与投影示例

下面的 JSONL 按物理顺序展示首次请求的基线及相关 Entry 片段，便于对照字段。[段文件](0004-storage.md)每行一条 Entry，一次提交可发布多行。示例中 3 是模型请求的 CallId，5 是工具 CallId，后者用于配对，原始 Provider ID 仅用于协议适配。

```jsonl
{"id":"1","timestamp":1798421292987,"type":"message","turn":"1","message":{"role":"user","content":[{"type":"text","text":"Read README.md"}]}}
{"id":"2","timestamp":1798421292997,"type":"message","message":{"role":"system","content":"You are Octoii.","sections":[{"name":"instructions","content":"Run tests."}]}}
{"id":"4","timestamp":1798421293017,"type":"message","turn":"1","message":{"role":"assistant","model":"example/model","content":[{"type":"text","text":"Checking the file."},{"type":"tool_call","id":"5","name":"read","arguments":{"path":"README.md"},"providerData":{"callId":"call_xyz"}}],"stopReason":"tool_calls","usage":{"input":120,"output":24}}}
{"id":"6","timestamp":1798421293037,"type":"message","turn":"1","message":{"role":"tool_result","callId":"5","name":"read","status":"completed","content":[{"type":"text","text":"# Octoii"}],"details":{"bytes":8}}}
```

Entry 2 在历史中排在用户输入之后，构建请求时置于最前。以 Entry 6 为 cutoff 的请求包含调用 5 和对应结果 `# Octoii`。若在请求发出后收到追加指导，原样重试仍使用冻结的请求。新指导等到下一次正常请求再注入。协议适配只改变发送格式，历史中仍保留原始调用和结果。

## 从历史到请求

1. [Context](0005-context.md) 选择本轮指令、可选的当前 Markdown 摘要和[连续的近期对话](0005-context.md#选择压缩范围)。按[摘要投影规则](0005-context.md#结果检查与投影)临时插入历史摘要，保留工具调用与结果配对。
2. 根据目标模型的能力构造 Request，包含 model、instructions、items、tools 和 options。模型标识按第一个斜杠分为 provider 和模型名。能力包括窗口、输入模态、推理和工具支持。最大输出容量未知时仍允许构造请求。
3. 内置适配器编码请求并解析返回字节。宿主提供认证、传输和取消。三种协议统一采用无状态 Responses 语义。每次请求都从 Thread 构建完整的当前窗口，包括指令、必要的工具调用与结果以及适用的摘要。仅 responses 编码器设置 store=false，省略 previous_response_id 和 conversation。其他编码器按目标协议发送完整上下文。不得依赖服务端会话、连接复用或上次请求的缓存命中。
4. 宿主也可按稳定名称注册外部 Provider，直接接收 Request 并返回相同的流事件。接收独立、完整的逻辑请求，无需模拟 HTTP。注册名冲突报错，不允许静默替换。恢复时缺少实现则等待重新绑定。

### 请求用途

内核在请求意图中区分对话与摘要。两者共用下述流校验、绑定检查和尝试身份，同一 Thread 串行执行对话与摘要请求。只有对话请求可以消费用户输入、生成业务调用批次或结束 Turn。摘要请求不声明工具，不要求 JSON 输出或指定响应 Schema。仅将正常结束的可见文本交给[压缩流程](0005-context.md#结果检查与投影)。拒答、工具调用、截断或协议错误不能发布为摘要。摘要响应不追加为普通助手消息。摘要输入超限由压缩流程缩小分块，不能再触发一次嵌套压缩。

### 请求身份与重试

[Thread](0001-thread.md) 为每个逻辑请求分配 CallId。发送前在同一 Commit 的 model 快照中固定用途、cutoff、已消费输入、configRevision（取自 State.config.revision）、ModelRef、实际协议与无凭据的服务来源、工具与指令声明、ModelOptions 及剩余尝试预算。cutoff 是请求所见历史前缀最后一条记录的 EntryId，数值可能小于更早的记录。按历史顺序读取至该条为止。原样重试只依赖该前缀和冻结的请求材料，不合入后来更新的 State.config、execution.steering 或磁盘指令。版本号只用于标识，无法据此还原历史配置。摘要请求还须固定选定范围、压缩基线、首个摘要 CallId 和启动时的轮次归属。分块请求各用自己的 CallId，后续用户输入不改变摘要归属。独立压缩在同一实例内可按策略重试，重启时按[独立压缩的恢复](0004-storage.md#独立压缩的恢复)收尾。

- 原样重试保留 CallId，换用新的 Attempt，不重新追加用户消息。若当前限制已禁止原传输目标或原请求内容，不能原样重发。旧尝试的分片和终态不能进入新尝试。
- 改用另一模型、压缩后重建窗口或改变可用工具集合时，创建新请求并关联原操作。不得借新 ID 清零本轮重试预算。新配置不改写在途请求，宿主在实际执行时应用当前策略。
- 恢复时核对 ModelRef、实际协议和服务来源。仅凭同名不能复用原请求、认证或不透明续传字段。端点或绑定变化时暂停，交由宿主确认后重新构造请求。禁止将原请求或续传数据自动发送到替代服务。

## Responses 适配层的四种 Item

Item 用于流式组装和协议转换。成功响应按位置收敛为一条 AssistantMessage，工具结果以 ToolResultMessage 配对。磁盘无需同时存一份 Item 列表。

| Item | 最小语义 |
|---|---|
| message | role 及有序文本、图片、文件或拒绝内容 |
| reasoning | 允许展示的摘要、来源及可选的不透明续传数据 |
| function_call | 内部调用 ID、名称、参数 JSON 和完整性状态 |
| function_call_output | 对应调用 ID、结果状态与模型可见内容 |

模型来源记录在 AssistantMessage 中。各块可用 providerData 保存必要的原始 item id、call_id、签名或加密续传材料。仅兼容绑定能取回原值，摘要、普通订阅及不兼容目标均排除这些字段。

### 身份与配对

以 Assistant EntryId 和块位置定位内容，以内部 CallId 配对调用和结果。供应商标识只在适配层使用。

例如模型在位置 0 和 1 分别调用 read，但两者都返回 call_id=x。若位置能唯一确定两次调用，内核分配两个不同的 CallId，后续结果分别引用各自的 CallId。目标协议允许重写时为两对生成不同的传输标识。若其要求原始 ID 且无法区分，报告映射冲突，不按名称或完成顺序猜测。切换模型或压缩时，禁止只保留调用或结果的一半。

## 流式归一化

Provider 将下列 ModelEvent 通过 Input.model_event 逐项送回。Thread 可通过 Event.message_update 交付临时文本和公开推理增量。只有成功组装的完整对话响应才能成为 AssistantMessage。失败尝试只保存失败原因、用量、预算与后续决定，禁止将内部推理或原始传输帧透传给订阅者。

| 事件 | 约束 |
|---|---|
| Began(index, item) | 本次尝试内分配唯一输出位置 |
| Delta(index, part, text) | 增量属于已开始的 Item，part 包含块序号与类型，类型为 text、refusal、reasoning、summary 或 arguments |
| Ended(index, item) | 结束该位置，保留最初分配的调用 ID |
| Finished(response) | 唯一终态，按位置汇总 Item、完成原因和 Usage |

嵌入协议将块序号写为 block，类型写为 part，默认块号为 0。Began 声明首块类型。工具调用以 arguments 和 name 开始，内核立即保留 CallId，参数仅允许块 0。Ended 可附带指定块的完整 snapshot，核对前缀后关闭整个输出位置。Finished 携带完整 content 时，按位置和块号展平核对。参数按解析后的 JSON 值核对，对象键顺序不影响匹配。拒答可作为可见文字交付，不能与工具调用共同派发。

原生驱动以有界队列将分片从传输任务交给前台，只有前台调用 Thread.step。Responses 跳过没有公开内容的私有推理项，按输出位置依次确定公开序号。后续项先到时，已验证的分片暂存到前面的项结束。Messages 保留公开块顺序。Completions 的调用名称和参数可分次抵达，完整后才交给组装器。三者均以协议终态和内核最终校验作为派发前提。

### 组装规则

1. HTTP 适配器接收字节，Provider 按尝试内序号投递规范化分片。传输序号、输出位置 index 和内容块序号各有用途。一个 Item 可以有多个同类型块，单个参数字符串使用块 0。按位置及块号分别累积，按输出位置和块顺序组装，不能按到达时间拼接不同块。
2. 同一位置只允许一次 Began 和一次 Ended。未开始或已结束的位置收到 Delta、重复开始、类型突变都属于协议错误。只有最终快照的适配器可以从完整 Item 补发 Began 和 Ended。结束快照包含完整文本时校对已接收前缀，只补缺失后缀。若不一致，报告错误，禁止将冲突参数交给工具。
3. 限制单条事件、内容块数、输出项数、参数及总字节。校验上限后再扩容，禁止按未经校验的外部索引直接分配数组。解码器必须支持任意字节切分、跨块 UTF-8 和单块多事件。
4. 每个尝试只接受一次 Finished。传输失败、取消、协议错误或没有终态就断流时，由内核结束尚未结束的 Item，标记 incomplete，并合成相应的非成功终态。已展示文本可留作诊断，不能当作成功答复进入下一次请求。迟到的重复终态不得重复计费或派发工具。

### 内置 Responses 适配器示例

| 输入 | 内核处理 |
|---|---|
| response.output_item.added | 为输出位置建立 Began |
| response.output_text.delta、response.function_call_arguments.delta | 分别累计文本块和参数 |
| response.output_text.done、response.function_call_arguments.done | 只结束相应内容，不能据此派发工具 |
| response.output_item.done | 校对该 Item 的完整快照并 Ended |
| response.completed | 校验全部位置及完成状态后才可 Finished(completed) |
| response.incomplete、response.failed、error | 区分未完成与失败，结束当前尝试 |

参照 [OpenAI 流式响应指南](https://developers.openai.com/api/docs/guides/streaming-responses)。其他协议自行识别等价终态。普通连接关闭不能替代成功信号。

### Anthropic Messages 适配器

`messages` 使用 [Messages API](https://platform.claude.com/docs/en/api/messages/create) 的原生请求与响应格式。协议适配只发生在模型边界，沿用同一套 Message、CallId、ToolResult、Usage 和重试规则。

- **请求**。将有效系统指令折叠到顶层 system，按原顺序编码用户与助手的内容块，保留文本与图片。内置工具使用 input_schema。摘要请求不声明工具。必填 max_tokens 使用[预算计算](0005-context.md#预算与触发)得到的实际输出上限。
- **工具配对**。助手的 tool_use 归一化为 tool_call，保留供应商 ID 映射。下一条 user 消息先放同批 tool_result，按声明顺序用 tool_use_id 配对，再放新增指导。失败或中断以错误结果及相应诊断回传。协议生成的 user 包装不创建 user Entry，也不消费额外输入。
- **流式组装**。按 [Messages 流式事件](https://platform.claude.com/docs/en/build-with-claude/streaming) 的块索引组装内容。input_json_delta 的 partial_json 先拼接再解析。content_block_stop 仅关闭该块。收到 message_stop 后核对 stop_reason、块完整性与参数，再产生规范化终态。非流式响应走同一终态检查。仅完整的 tool_use 终态可派发客户端工具。max_tokens 表示输出截断，流内错误或提前断流均不派发。
- **用量**。input_tokens、cache_read_input_tokens、cache_creation_input_tokens 和 output_tokens 分别映射到 input、cacheRead、cacheWrite 和 output。按字段合并 message_start 初值与 message_delta 累计值，不重复相加。思考签名等专属材料遵守来源隔离规则。

### 工具声明与派发边界

Provider 仅为当前启用的 read、write、edit、grep、glob、shell 和 execute 编码原生工具声明。各协议编码器直接使用 [Zig 类型生成的声明](0003-tools.md#内置工具)，必要的字段适配限定在本次请求内。MCP 和宿主注册工具通过 Code Mode 发现，不经过 Provider 的工具声明编码器。

只有对话请求的成功终态和完整的调用批次才能进入 [工具管线](0003-tools.md)。无需钩子交互的顶层只读结果可在 Step 结束时与 AssistantMessage 一起提交。持久 execute 必须在首次启动脚本前确认完整响应与启动输入。按 [RFC-0004](0004-storage.md) 在可恢复的钩子挂起或副作用派发前提交完整响应、调用身份与必要依赖。若崩溃前已提交完整响应，恢复从该批次继续，不能再次请求模型生成同一批调用。

截断、取消或失败时，即使某个调用的参数已经构成合法 JSON，整个尝试都不执行工具。对已进入历史的调用补齐未执行结果。完整响应中的参数对象先经过[基础检查与可选的前置钩子](0003-tools.md#参数检查与前置钩子)。Provider 不提前按内置工具类型拒绝可修复的字段。最终参数无法解码为 Zig 类型或未通过工具参数检查时，按原调用 ID 返回 invalid_arguments，不交给宿主执行。模型正常拒答属于消息内容，不能按网络失败自动重试。

顶层工具的 interrupted 结果或带 restart_limit 诊断的失败结果按原调用配对为 tool_result，保留结果未知或恢复次数耗尽的诊断。若 Turn 未取消且没有其他终止原因，批次收尾后将结果交给模型继续规划。工具恢复不触发模型请求重试，也不消耗 maxRetries。

## 换模型与失败处理

切换只改变下一次请求的投影。普通文本及已配对的工具历史继续可见。签名、加密推理和供应商专属 ID 仅对来源及协议兼容的目标回传。不能证明兼容时省略可选字段。若省略会使目标请求失效，应报告能力错误。不得把不透明数据转成提示词。目标模型缺少必要的附件或工具能力时也应明确报告。更小的窗口触发重新计量，必要时先压缩。

### ModelError 与 RetryPolicy

适配器将失败归一化为 ModelError。必填 kind 和脱敏的 message，可附 HTTP status、服务错误码 code 和服务要求的最短等待 retryAfterMs。优先识别服务明确报告的原因，例如同为 429 的临时限流和配额耗尽。Thread 按 kind 决策，不另设 retryable 标记。HTTP 客户端、适配器和外部 Provider 均不得在一次尝试内自行重发模型请求。内核不自动切换模型或 Provider。

| kind | 处置 |
|---|---|
| network、timeout、rate_limit、overloaded | 使用普通重试预算。传输断流按 network 处理，已确认的协议违规归 protocol |
| context_overflow | 仅走一次独立的溢出恢复路径 |
| authentication、quota、invalid_request、protocol、unknown | 报告错误并停止，不自动重发 |

RetryPolicy 仅由 SDK 覆盖，首次提交请求时固定。默认 maxRetries 为 5，不含首次请求。baseDelayMs 为 2000，maxDelayMs 为 60000，后者限制单次等待。第 n 次普通重试从 1 开始，本地等待为 baseDelayMs 乘以 2 的 n−1 次方，按上限饱和计算。实际等待取本地等待与 retryAfterMs 的较大值。服务要求超过上限时停止并报告建议等待，不得提前重发。maxRetries 为 0 时关闭普通重试。上下文溢出后的压缩重建独立计次，不重置普通重试预算。

| 情况 | Turn 的处理 |
|---|---|
| 限流、临时服务故障、传输中断 | 在普通重试次数和单次等待上限内退避，由宿主定时唤醒。服务要求的最短等待超过预算时停止 |
| 上下文溢出 | 按 [RFC-0005](0005-context.md) 强制压缩后最多再试一次，重复溢出直接报告 |
| 输出截断 | 标记未完成，不当作输入窗口溢出，不自动执行截断批次 |
| 认证、配额、协议或能力错误 | 报告具体原因，等待修正或结束，不能盲目重试 |
| 用户取消 | 按 RFC-0001 收尾，禁止触发重试或后备模型 |

## Usage 与 Cost

Provider Adapter 将每次尝试的用量归一化为 Usage。Token 字段均为可选 u64，缺失表示未知，零表示已知为零。估算的上下文长度不写入 Usage。

| 字段 | 统计口径 |
|---|---|
| input | 普通输入，排除缓存读取和写入 |
| cacheRead、cacheWrite | 本次读取、写入缓存的输入，互不重叠 |
| output | 全部输出，包含推理 |
| reasoning | output 中的推理部分，只作明细 |
| total | 优先保留 Provider 报告的总量，缺失时仅在四项完整时求和 |
| cost | 可选 Cost，按下述规则确定来源 |

完整输入 = input + cacheRead + cacheWrite。四项合计 = 完整输入 + output。若上游报告完整输入，适配器只扣除已包含且能确定的缓存部分。无法拆分时保留已知总量，普通输入保持未知。可由上游完整输入与输出计算总量，再用 total − output 恢复完整输入，前提是口径一致且差值非负。累计快照覆盖已报告字段，增量只累加一次。计数运算检查溢出和下溢。

Cost 的 input、output、cacheRead、cacheWrite 和 total 均为可选非负有限 f64，单位 USD。source 为 provider 或 estimated。优先采用 Provider 报告的美元总额，包括零。只有同口径的已知分类费用才随总额保存，不用估算值填补实报明细。无实报总额时，若能完整估算则采用整组估算值；否则仅保留可用的实报明细。没有可用费用时 cost 为空。

ModelDefinition.pricing 可分别声明四项单价，单位为每百万 Token 的美元数。按本次请求固定的单价计算各项 Token 数乘单价再除以一百万。用量为零的项无需单价。用量未知或非零项缺价时不能推算总费用。推理已含在输出中，不重复收费。重试和恢复沿用请求快照，历史费用不随配置重新定价。

每次模型尝试的用量只选一个载体。生成 AssistantMessage 时，Usage 随该消息保存，包括发起工具调用的回复。没有生成 AssistantMessage 时，通过 [usage Entry](0004-storage.md#非消息用量) 记录，包括每次摘要请求、失败、取消或中断的尝试。按 Thread、CallId 和 attempt 区分尝试。同一尝试只计一次，重试产生的新消耗单独计入。Thread 累计分别汇总实报和估算金额，存在未知用量或费用时标记对应汇总不完整。

## 验收

以下场景使用本地固定响应，覆盖内置适配器与外部 Provider，不需要真实账号。

| 场景 | 预期结果 |
|---|---|
| 逐字节切分包含中文的响应，再将多个事件合并投递 | 最终 Item 与一次性解码相同 |
| 同一消息的两个文本块与另一位置的参数增量交错 | 块边界与调用位置均保留，不重复追加结束快照 |
| 两次调用缺失或共用供应商 ID，后一个先完成 | 独立内部 ID，按声明顺序配对；无法表示时明确失败 |
| 已收到参数完成和 Item 完成，随后断流或报告截断 | 零钩子请求、零工具执行，响应未完成 |
| 未开始的增量、冲突快照或超限位置 | 有界失败，无工具派发 |
| 第一次尝试断流，重试中收到旧终态；新终态重复投递 | 不混合两次输出，最多派发一批工具 |
| 响应已提交，首个工具尚未执行时重启 | 恢复原调用身份，不再次请求模型 |
| A 调用工具后切换 B 再回到 A | B 看不到 A 的签名，配对保留，原历史不变 |
| reasoning 缺省、off 和不支持的等级 | 分别保留默认行为、显式关闭和报告能力错误 |
| SDK 请求上限高于已知模型上限 | 在派发前报告能力错误，不悄悄改值或切换 Provider |
| SDK 指定 maxOutputTokens 后修改配置并恢复 | 预算与请求均使用原上限，原推理设置不变 |
| 压缩后首次对话请求前更换工具集，保留区间内仍有旧 system 差量 | 按新工具集建立一份完整基线，旧差量不生效，下一次无变化不写入 |
| 基线随请求发布后、模型派发前中断 | 重启沿用原 cutoff 与声明，基线不重复追加 |
| 在请求中途修改模型，随后发生原样重试 | 重试使用原模型，新逻辑请求使用新模型 |
| 完整输入 10000，缓存读 8000、写 0，输出 1500 含推理 500 | input 为 2000，total 为 11500。普通输入、缓存读、输出每百万单价分别为 2.5、0.25、10 时估算 0.022 USD |
| 同一用量实报 0 USD，或无实报且缺缓存读单价 | 前者保留 provider 与零费用，后者总费用未知 |
| 连续临时失败，使用默认策略 | 首次请求后依次等待 2、4、8、16、32 秒，第六次失败后停止 |
| 首次限流分别要求等待 10 秒和 61 秒 | 前者等待 10 秒，后者立即报告且不重发 |
| 429 表示配额耗尽，或 SDK 将 maxRetries 设为 0 后断流 | 不安排普通重试，保留已知用量，不派发部分工具调用 |
| 首次尝试失败后同一 CallId 重试成功 | 首次用量只在 usage Entry，第二次只在 AssistantMessage，累计值包含两次实际消耗 |
| 收到累计用量 10、20 和最终值 20 | 该尝试合计 20，未报告的字段仍为空 |
| messages 同批两个 tool_use，结果逆序返回且有新指导 | 按声明顺序配对生成 tool_result，指导在后，无额外用户记录 |
| messages 参数跨多个 SSE 事件，块完成后断流、报错或 max_tokens 截断 | 即使参数可解析也不派发，完整成功响应仅派发一次 |
| messages 缺省输出上限并在重试前更改配置 | 首次预算、请求 max_tokens 与重试值一致；累计用量和缓存明细只计算一次 |
| 内存 Provider 与内置协议返回等价的固定响应 | 产生相同的规范化工具名称、参数及调用顺序 |
| 同一 Provider 下两个模型的窗口与模态不同 | 逐模型选择预算和输入能力，不继承兄弟模型配置 |
| 同名服务更换端点后恢复请求 | 暂停核对，旧凭据和专属续传数据不自动发送 |
| 内置 HTTP、宿主替换传输和外部 Provider | 等价响应产生相同的工具准入与用量结果 |
| 同一 Provider 下只有一个模型指定 completions | 仅该模型覆盖 Provider 默认协议；两层未指定时使用 responses |
| 离线加载只有 Provider 预设的安装 | 可列出连接预设，不自动请求模型列表，不虚构模型或窗口大小 |
