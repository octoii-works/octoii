# RFC-0001 · Thread、Turn 与宿主驱动

**Approved · 2026-12-27 · [系列索引](0000-architecture.md)**

Thread 是唯一顶层运行实体。一个 Turn 从一条用户任务开始，可跨多次模型请求和工具批次，直到完成、失败或取消。同一个 Thread 最多有一个活跃 Turn。不同 Thread 由上层调度。

## 对外操作

| API | 语义 |
|---|---|
| init / restore | 使用宿主提供的身份、种子和依赖创建实例，或按 RFC-0004 重建实例后继续驱动 |
| prompt | 空闲时开启 Turn，活跃时追加指导。可带 RequestId，返回 Receipt { entry, turn } |
| cancel | 指定启动该轮的用户 EntryId，迟到请求不能波及下一轮 |
| configure | 原子应用配置补丁。校验失败保留原配置 |
| compact | 请求[同步压缩](0005-context.md#选择压缩范围)，未配对的工具批次先收尾 |
| fork | 从最近完整且已提交的空闲窗口创建独立 Thread |
| status | 返回 idle、running 或 waiting 及当前轮的起始 EntryId（若有） |
| deinit | 释放实例资源，不隐式删除历史或执行 I/O |

prompt 回执只表示已受理，执行结果通过轮次结束通知交付。两次 prompt 可以共享同一 Turn，无独立 steer、follow-up 队列或每条输入各自的输出流。创建、恢复、分叉和释放属于生命周期。

## Command、Event 与 Effect

底层每次接受一份 Delivery（Command 或 Result），只通过返回值输出一个完整批次。内核不维护订阅者，不在推进过程中调用 Observer。每个实例只有一个串行驱动者，分配失败不能交付半批动作。

```zig
pub const Batch = struct {
    events: []const Event = &.{},
    effects: []const Effect = &.{},
};

pub fn step(self: *Thread, delivery: Delivery) !Batch
```

Event 供观察，无需回执。Effect 仅有 model、tool、hook、load、commit、timer、cancel 七种，移除 Effect.emit。两数组各自有序，均可为空。宿主先按顺序分发全部 events，再处理 effects。即使动作立即完成，也在后续 step 交付结果。高级 SDK 和低层宿主共用这条路径，见 [0006](0006-host.md)。

### 公开 Event

| 生命周期 | 事件 | 关联与交付语义 |
|---|---|---|
| Turn | turn_start、turn_end | 以启动用户消息的 EntryId 关联。首批受理确认后开始；完成、失败或取消的终态提交确认后结束。追加指导不开新轮 |
| Step | step_start、step_end | 以本次对话模型 CallId 关联。覆盖完整响应及其工具批次，重试按 attempt 区分 |
| Message | message_start、message_update、message_end | 创建时预分配 EntryId。开始时提供角色，更新仅传增量，结束时交付完整消息的公开投影。未形成 Entry 可跳号 |
| Tool | tool_start、tool_update、tool_end | 以 CallId 和尝试身份关联。嵌套调用提供父 CallId。开始、进度、实际结束与模型结果消息分别表达 |
| Compaction | compaction_start、compaction_end | 关联摘要请求 CallId。成功要等新段发布确认，失败须标明原因 |
| Retry | retry_start、retry_end | 关联原 CallId 与尝试身份，区分等待、重试完成及失败 |
| Commit | committed | 一次确认发布一份 Position 和本批公开 Entry，详见下文 |

共 15 种，无独立 EventId。模型流式增量还要关联尝试和分片位置，避免把旧尝试拼入新消息。工具进度按 [0003](0003-tools.md) 独立处理，允许省略。旧尝试、已失效或已结束调用的进度直接忽略。消息、工具的结束只表示运行时完成，不能据此推断已经落盘。并行工具可按实际完成顺序报告 tool_end，顶层结果消息仍按声明顺序排列。

含工具调用的 AssistantMessage 也要在 message_end 交付已知 Usage。订阅者按消息与尝试身份计量，收到同一 Entry 的 committed 时不重复计费。未产生 AssistantMessage 的模型尝试通过 committed.entries 中的 [usage Entry](0004-storage.md#非消息用量) 交付，不新增 Event。公开消息过滤不透明续传材料及凭据。

### committed 的确认边界

`Effect.commit` 请求存储，`Result.committed` 是宿主确认，`Event.committed` 是内核在确认后通知上层。通知包含提交结束位置 position 和该次 entries 的公开投影，不包含 Execution、Code Mode Store 元数据、脚本重放材料、存储锁或写入身份。只有执行进度变化时 entries 为空；切段成功时以新段首批的结束位置通知。继承消息保留已有 EntryId，不重新发布其生成过程。

- 每个成功的逻辑提交在同一实例内通知一次。明确失败或结果未知时不通知。核实已发布后通知一次，重复确认不重复通知。内存模式也有逻辑提交位置，不保证重启后可恢复。
- 先发布 committed，再发布依赖它的 turn_start、turn_end 或成功的 compaction_end。所有依赖该提交的外部动作都在事件分发后处理。原有消息按 EntryId 更新保存状态，避免重复渲染。
- 重新打开 Thread 不重播旧 Event。宿主从已提交窗口和当前执行状态恢复展示。宿主可依据 Position 发现进度变化并重新加载当前状态。纯状态提交会覆盖旧 State，无法从历史逐条补发所有 committed 通知。

例如一次安全读取可先交付助手的 message_end、工具生命周期和结果消息。存储确认后，单个 committed 同时包含助手与工具结果两条 Entry。最终答复的 committed 排在 turn_end 前。若只读阶段中断，尚未确认的展示内容可能在恢复后消失。

## 身份与输入去重

| 名称 | 规则 |
|---|---|
| ThreadId | 宿主生成 UUIDv7，内部 u128，跨语言沿用 32 位小写十六进制表示 |
| EntryId | 内核给每条长期记录分配的 u64。Message 没有独立 ID |
| CallId | 内核给逻辑模型请求、工具及脚本子调用分配的 u64。Provider 的字符串 ID 只在适配层使用 |
| RequestId | 宿主提供的可选字符串幂等键，作用域为当前 Thread |
| Ticket | { id: CallId, attempt: u32 }，attempt 从 1 开始，重试或改参产生新尝试 |
| Position | { revision: u64, segment: u32, offset: u64 }，每次发布递增 revision，包括不追加 Entry 的提交 |

每个 Thread 共用一个从 1 开始的递增分配器，EntryId 和 CallId 在 Zig 中类型不同。允许跳号，禁止回绕。每次 Commit 在 State 中保存 nextId，压缩和分叉继承上界。新 ID 不复用已提交身份。提交时分配的身份也必须计入上界。物理顺序由段内记录决定，不能按 ID 排序重建上下文。

Receipt.entry 指向受理的 user Entry，Receipt.turn 指向启动该轮的 user Entry。例如 2 启动、6 追加，回执分别为 (2,2)、(6,2)。无独立输入或轮次计数器。所有非 system 消息的 [Entry](0004-storage.md#entry) 显式保存 turn。可选 requestId 仅属于 user Entry。省略键表示新提交。相同键与相同输入（含附件、管道边界）返回原回执，不同内容报冲突。当前段未命中时按需查封存段，查询失败不创建新任务。

Ticket 在宿主绑定的 Thread 实例内解释。校验 Result 类型、调用身份、尝试及当前阶段；隔离旧实例回调，尤其是尚未落盘的读取。迟到、重复和失配的结果不推进状态。

## 执行快照

State.execution 保存完整恢复入口，可引用当前段内的声明、临时执行日志的已提交前缀和已发布 Blob。无需读取上一份快照。null 表示空闲。执行中保存启动 EntryId、尚未注入的指导及本轮剩余预算。以下是语义字段，不要求在每个调用中重复存储。

| 分支 | 恢复所需信息 |
|---|---|
| model | CallId、请求用途、模型与绑定、cutoff（EntryId）、系统指令和工具声明快照、生成选项、输入消费边界、attempt、[重试策略](0002-model.md#modelerror-与-retrypolicy)、剩余普通重试次数、溢出恢复标记与可选 retryAt。重启时将中断计入尝试预算，费用以已知用量为准，退避时恢复等待 |
| tools | Assistant EntryId、按 CallId 记录的调用状态、取消意图。并行度、Hook、Code Mode 和连续中断计数均隶属该批次 |

声明中既没有对应状态也没有已交付结果的调用为隐式 pending。before 保存待决 Hook 和改参尝试，running 保存执行意图、实际参数、绑定、重放策略及恢复进度，after 保存真实结果和待决转换，completed 保存已完成但尚不能按序交付的结果。结果已作为 tool_result 消息提交后不再复制。脚本状态依 [0003](0003-tools.md) 保留在父调用内。

## 提交与事件顺序

同一实例最多拥有一个存储交换。回执查询、普通提交和提交结果核实互斥。内核暂存可重算的进度，在[持久化边界](0004-storage.md)发布原子 Commit。无 Store 时在内存立即确认。

- 收到 commit 后，宿主暂存后续 Command 和普通 Result，按到达顺序保留，优先送回对应提交的确认。队列满时施加背压，不能丢弃已接收的事件。绕过此约定调用 step 时返回忙，投递内容仍归调用方，不能当作已受理。
- 确认必须匹配当前 Ticket、预期 Position 和实际结束位置。确认丢失时按原字节核实。重复确认不得再次发布结果。
- 明确未提交时可重试同一变更集。结果不明时进入 waiting，先核对存储中的提交位置。不能回退到内存模式，也不能把未确认的动作当作已执行。
- 取消和完成以 Command 和 Result 被内核接受的顺序裁决。已发出的提交不能被撤销。排在结束提交之后的输入在确认后开始新 Turn；提交失败时先解决该提交，再处理排队的输入和结果。

## Turn 如何推进

ThreadStatus 只有 idle、running、waiting。进行中的模型请求、普通工具执行、压缩和退避都属于 running。压缩沿用 model 分支的摘要用途，处理完毕后再继续对话，不启动后台压缩任务。需要等待前置钩子、恢复尚未执行的调用所需的绑定或核实存储提交时为 waiting。单凭外部操作结果未知不得进入 waiting。waiting 不冻结整个 Thread，仍可接收匹配的结果。若有不依赖该钩子的并行操作，它们可以结束并保存结果。提交期间遵守上一节的顺序。

| 当前阶段 | 收到的事实 | 下一步 |
|---|---|---|
| 空闲 | 新输入 | 同一次提交保存 user Entry、受理归属和 model 快照 |
| 准备 | 指令、预算和必要的压缩就绪 | 按顺序收取待注入输入，构建不可变请求并记录消费位置 |
| 模型响应中 | 流式增量 | 只展示进度，不能执行参数片段 |
| 模型响应中 | 成功终态，含工具调用 | 按 [RFC-0002](0002-model.md) 校验完整 Item 和调用批次，按工具的副作用决定提交时机 |
| 模型响应中 | 成功终态，无工具调用 | 若有已接受但未注入的指导，继续准备；否则提交本轮完成 |
| 模型响应中 | 失败、截断或取消 | 依据原因重试、压缩或结束；不执行被截断的批次 |
| 工具批次 | 单项结果 | 按下述规则收齐结果，所有调用配对后回到准备阶段 |
| 任意活跃阶段 | 匹配的取消 | 停止新业务派发，核对在途调用后结束 |

阶段属于内部进度，不增加公开状态。turn_end 记录和同名事件的 status 使用 TurnStatus（completed、failed、cancelled）。工具结果使用独立的 ToolStatus。每轮只提交一次 [turn_end Entry](0004-storage.md#turn-终态)，与 execution=null 同批确认后回到 idle。先通知 committed，再发同名 turn_end Event。恢复时读取记录，不重发事件。

### 追加指导（Steering）

除正在取消的阶段外，prompt 在活跃轮内只追加指导，没有 followUp 队列。等待钩子返回或压缩期间到达的消息先保存，不改写已发出的请求。普通输入不能代替 hook_resolved。宿主可在钩子中跳过调用，也可以显式取消当前 Turn。

构建下一次正常请求时记录本次实际消费的 user EntryId 及注入边界。工具批次期间受理的指导在完整结果之后注入。cutoff 指向请求所见前缀末端，不能仅凭 ID 大小推导消费顺序。压缩和重试不消费新输入。失败或取消时，在结束提交中保留未处理输入的归属和处置，终态通知按受理顺序列出其 EntryId，不自动开始下一轮。重投同一 RequestId 返回原 Receipt。

### 工具批次与并发

一个 Step 包含一次完整对话响应及其产生的工具批次和结果。没有调用时可与 Turn 终态一次提交。按 [RFC-0003](0003-tools.md) 决定并发，每个调用独立占槽。Segment 按提交顺序追加，模型历史按声明顺序配对，脚本按实际交付顺序恢复 Promise。

例如 A、B 同时读取，B 先完成。若 B 的结果已随其他事实提交，恢复后只补 A。若 B 尚未提交，允许重读。两种情况下下一次模型输入都先呈现 A、B 的完整结果，再呈现排队指导。任何依赖 B 的写入派发前必须先提交 B。

## 取消与恢复

1. 取消必须指向当前轮的起始 EntryId。重复取消不重复派发。接受取消后不再发起模型请求、业务重试或新工具调用。将取消意图、失效的钩子请求与在途调用身份一起提交。确认后通知宿主停止计时器、撤销钩子并取消在途操作。
2. 对已记入历史但未派发的调用补齐取消结果。已完成的结果保持原样。取消请求本身不能证明外部操作未生效。
3. 宿主停止在途工作，按原 Ticket 返回已知结果。能确认取消时记录 cancelled。宿主失去结果来源或恢复时只剩可能已执行的副作用意图，按 [RFC-0004](0004-storage.md#哪些操作可以继续) 记录 interrupted。保留诊断，不将取消意图当作工具已停止的证据。
4. 可确认无副作用的读取和模型流可在本地关闭尝试并忽略迟到结果。所有调用配对后提交取消终态。取消期间的新 prompt 返回明确的“正在取消”，不接收输入。旧 Turn 的钩子回执、计时器及流式事件不能推进新 Turn。
5. restore 只从已提交位置重建状态，先校验绑定、当前能力及已有结果，再按操作类型决定恢复动作。跨实例的操作与尝试 ID 不得复用给其他请求。恢复到取消中时仅收尾，不重放工具或恢复脚本运行。工具可为 interrupted，所属 Turn 仍以 cancelled 结束。

## 动态配置

每次成功变更递增 configRevision，通过 config Entry 保存版本及显式偏好差量。配置变更本身不创建 Turn。模型、推理强度和指令在下次请求生效，预算在下次构建窗口时生效。执行中的请求保留原配置。停用工具立即阻止尚未执行的调用，并使相关前置钩子回执失效。已发往宿主的动作由宿主在真正执行前重新检查权限，内核不能追溯撤销已经发生的副作用。脚本保留原绑定用于确定性重放，原绑定不授予执行权。恢复要求宿主重新提供绑定和当前限制。

## 验收

- 流式输出最后一个分片之后、结束判定之前追加输入，仍在本 Turn 处理一次。
- 同一事件序列在内存宿主下两次运行，得到同序的 CallId、参数及终态。
- 取消 A 后启动 B，再收到 A 的结果或取消请求，B 保持不变。
- 工具停用与前置钩子交错时，旧回执不能触发已经停用的工具。
- 输入回执丢失并跨压缩重启，使用相同 RequestId 重发得到原 Receipt，内容变化时报冲突。
- 结束提交尚未确认时到达新输入，确认后只创建一个新 Turn。重复提交确认不会再次派发模型请求。
- 压缩期间追加两条指导，下一次请求按顺序各包含一次。模拟请求重试后 History 不增加重复输入。
- 两个读取逆序完成，分别在第一个结果提交前后重启。未提交项允许重读，已提交项不再读取，历史结果按声明顺序各出现一次。
- 外部调用已生效但回执丢失时取消并重启。恢复后只提交一次 interrupted 结果，再完成取消。迟到回执不改变终态，调用次数为一。
- 在构建候选状态的各分配点注入失败，验证上一状态仍可用，宿主未收到部分 Effect。

- 同一提交先报告未知、再核实成功并收到迟到确认，只有一次 committed，且先于依赖它的终态和动作。
- 仅改变 Execution 的提交产生空 entries 通知。切段和重新打开时不重复生成继承消息或计费。
- 纯流式批次可以只有 events。宿主和 SDK 观察到相同顺序，订阅回调不能重入或重复派发。
