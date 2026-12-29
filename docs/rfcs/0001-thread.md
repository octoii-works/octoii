# RFC-0001 · Thread、Turn 与宿主驱动

**Approved · 2026-12-27 · [系列索引](0000-architecture.md)**

Thread 是唯一顶层运行实体。一个 Turn 从一条用户任务开始，可跨多次模型请求和工具批次，直到完成、失败或取消。同一个 Thread 最多有一个活跃 Turn。不同 Thread 由上层调度。

## 对外操作

| API | 语义 |
|---|---|
| init / restore | 使用宿主提供的身份、种子和依赖创建实例，或按 RFC-0004 重建实例后继续驱动 |
| prompt | 无活跃 Turn 时开启一轮，包括独立压缩期间。有活跃 Turn 时追加指导。可带 RequestId，返回 Receipt { entry, turn } |
| cancel | 按 CancelTarget 取消指定 Turn 或独立压缩。忽略过期目标 |
| configure | 原子应用配置补丁。校验失败保留原配置 |
| compact | 请求[同步压缩](0005-context.md#压缩调度)，在完整步骤边界合并重复请求 |
| fork | 从最近完整且已提交的空闲窗口创建独立 Thread |
| status | 返回 idle、running 或 waiting 及当前轮的起始 EntryId、独立压缩的首个 CallId（若有） |
| deinit | 释放实例资源，不隐式删除历史或执行 I/O |

prompt 回执只表示已受理，执行结果通过轮次结束通知交付。两次 prompt 可以共享同一 Turn，无独立 steer、follow-up 队列或每条输入各自的输出流。创建、恢复、分叉和释放属于生命周期。

## Input 与 Output

每个实例由一个驱动者串行推进。一次 step 处理一个 Input，返回零到多个有序的 Output。用户操作和宿主回送共用一个扁平联合类型。以下列出语义载荷，宿主注入的时间和异步回送的 Ticket 遵循[驱动契约](0006-host.md#驱动契约)。

```zig
pub const CancelTarget = union(enum) {
    turn: EntryId,
    compaction: CallId,
};

pub const Input = union(enum) {
    prompt: Prompt,
    cancel: CancelTarget,
    configure: ConfigPatch,
    compact: CompactOptions,

    model_event: ModelEvent,
    tool_progress: ToolProgress,
    tool_result: ToolResult,
    hook_resolved: HookResolution,
    transformed: TransformedResult,
    discovered: Discovery,
    loaded: Loaded,
    committed: CommitReceipt,
    commit_failed: CommitError,
    wake: Ticket,
    resume_binding: Ticket,
};

pub const Output = union(enum) {
    event: Event,
    effect: Effect,
};

pub fn step(self: *Thread, input: Input) ![]const Output
```

- **Input** 直接按标签分派。model_event 承载[规范化模型流](0002-model.md#流式归一化)。所有异步输入均按[对应 Effect](0006-host.md#宿主如何处理-effect)核对 Ticket 和当前阶段。Input.cancel 指定逻辑取消目标，Effect.cancel 指定要停止的操作 Ticket。
- **Output** 按数组顺序消费。Event 供观察，无需回执。Effect 仅有 model、tool、hook、discover、load、commit、timer、cancel 八种。discover 请求[发现指令和技能](0005-context.md#发现协议)，load 读取 Store。事件和动作可以交错，不按类别重排。内核不维护订阅者，也不在 step 内调用宿主。
- **原子交付**要求内核在返回前准备好整个切片。构造失败时保留上一状态，不消费输入，不交付部分输出。宿主处理完当前序列后才能再次调用 step，即使动作立即完成也要排队回送。异步操作可并发完成。

### 公开 Event

| 生命周期 | 事件 | 关联与交付语义 |
|---|---|---|
| Input | input_accepted、input_rejected | 每次 prompt 的受理结果分别携带 Receipt 或 InputError。命中相同输入时返回原 Receipt |
| Turn | turn_start、turn_end | 以启动用户消息的 EntryId 关联。首批受理确认后开始；完成、失败或取消的终态提交确认后结束。追加指导不开新轮 |
| Step | step_start、step_end | 以本次对话模型 CallId 关联。覆盖完整响应及其工具批次，重试按 attempt 区分 |
| Message | message_start、message_update、message_end | 创建时预分配 EntryId。开始时提供角色，更新仅传增量，结束时交付完整消息的公开投影。未形成 Entry 可跳号 |
| Tool | tool_start、tool_update、tool_end | 以 CallId 和尝试身份关联。嵌套调用提供父 CallId。开始、进度、实际结束与模型结果消息分别表达 |
| Binding | binding_required | 宿主声明工具暂时离线。确认等待状态后报告工具全名和原 Ticket，恢复时可以再次报告 |
| Compaction | compaction_start、compaction_end | 以首次摘要请求的 CallId 关联整次压缩，跨分块和重试保持不变。成功须等摘要发布确认，未成功须说明原因 |
| Retry | retry_start、retry_end | 关联原 CallId 与尝试身份，区分等待、重试完成及失败 |
| Commit | committed | 一次确认发布一份 Position 和本批公开 Entry，详见下文 |

共 18 种，无独立 EventId。模型流式增量还要关联尝试和分片位置，避免把旧尝试拼入新消息。工具进度按 [0003](0003-tools.md) 独立处理，允许省略。旧尝试、已失效或已结束调用的进度直接忽略。消息、工具的结束只表示运行时完成，不能据此推断已经落盘。并行工具可按实际完成顺序报告 tool_end，顶层结果消息仍按声明顺序排列。

含工具调用的 AssistantMessage 也要在 message_end 交付已知 Usage。订阅者按消息与尝试身份计量，收到同一 Entry 的 committed 时不重复计费。未产生 AssistantMessage 的模型尝试通过 committed.entries 中的 [usage Entry](0004-storage.md#非消息用量) 交付，不新增 Event。公开消息过滤不透明续传材料及凭据。

### committed 的确认边界

`Effect.commit` 请求存储，`Input.committed` 是宿主确认，`Event.committed` 是内核在确认后通知上层。通知包含提交结束位置 position 和该次 entries 的公开投影，不包含 Execution、Code Mode Store 元数据、脚本重放材料、存储锁或写入身份。仅受理指导或更新配置时 entries 为空。发布摘要只通知本次新增的记录，历史后缀不再交付。物理换段不产生额外事件。

- 每个成功的逻辑提交在同一实例内通知一次。明确失败或结果未知时不通知。核实已发布后通知一次，重复确认不重复通知。内存模式也有逻辑提交位置，不保证重启后可恢复。
- 先发布 committed，再发布依赖它的 input_accepted、turn_start、turn_end 或成功的 compaction_end。依赖该提交的 Effect 排在相应通知之后。原有消息按 EntryId 更新保存状态，避免重复渲染。
- 重新打开 Thread 不重播旧 Event。宿主从已提交窗口和当前执行状态恢复展示。宿主可依据 Position 发现进度变化并重新加载当前状态。纯状态提交会覆盖旧 State，无法从历史逐条补发所有 committed 通知。

例如一次安全读取可先交付助手的 message_end、工具生命周期和结果消息。存储确认后，单个 committed 同时包含助手与工具结果两条 Entry。最终答复的 committed 排在 turn_end 前。若只读阶段中断，尚未确认的展示内容可能在恢复后消失。

## 身份与输入去重

| 名称 | 规则 |
|---|---|
| ThreadId | 宿主生成 UUIDv7，内部 u128，跨语言沿用 32 位小写十六进制表示 |
| EntryId | 内核给每条长期记录分配的 u64。Message 没有独立 ID |
| CallId | 内核给逻辑模型请求、工具、脚本子调用及独立发现请求分配的 u64。Provider 的字符串 ID 只在适配层使用 |
| RequestId | 宿主提供的可选字符串幂等键，作用域为当前 Thread |
| Ticket | { id: CallId, attempt: u32 }，attempt 从 1 开始，重试时递增。前置钩子改参沿用原 Ticket |
| Position | { revision: u64, segment: u32, offset: u64 }，每次发布递增 revision，包括不追加 Entry 的提交 |

每个 Thread 共用一个从 1 开始的递增分配器，EntryId 和 CallId 在 Zig 中类型不同。允许跳号，禁止回绕。每次 Commit 在 State 中保存 nextId，压缩和分叉继承上界。新 ID 不复用已提交身份。提交时分配的身份也必须计入上界。物理顺序由段号和段内偏移决定，不能按 ID 排序重建上下文。

Receipt.entry 指向受理的 user Entry，Receipt.turn 指向启动该轮的 user Entry。例如 2 启动、6 追加，回执分别为 (2,2)、(6,2)。无独立输入或轮次计数器。所有非 system 消息的 [Entry](0004-storage.md#entry) 显式保存 turn。可选 requestId 仅属于 user Entry。省略键表示新提交。先查询已提交的 execution.steering，再按需查找已提交历史，包括压缩切点之前的记录。排除分叉继承的键。相同键与相同输入（含附件、管道边界）返回原回执，不重新提交或注入。不同内容报冲突，查询失败不创建新任务。

Ticket 在宿主绑定的 Thread 实例内解释。按异步 Input 标签、调用身份、尝试和当前阶段校验回送，隔离旧实例回调。迟到、重复和失配的结果不推进状态。

### Prompt 回执

```zig
pub const Receipt = struct {
    entry: EntryId,
    turn: EntryId,
};

pub const InputError = struct {
    kind: enum { invalid_input, input_too_large, request_conflict, cancelling, discovery, storage },
    message: []const u8,
};
```

同一实例最多有一个等待受理结果的 prompt。宿主将后续 prompt 排队，提前投递返回 Busy。受理完成后即可继续追加指导，无需等待 Turn 结束。若 step 返回 Busy、解码或分配错误，本次 Input 仍归调用方，不产生受理事件。内核处理 prompt 后，无论立即判定还是等待发现或存储回送，均通过 input_accepted 或 input_rejected 交付一次确定的结果。

| 场景 | 与受理相关的输出顺序 |
|---|---|
| 启动新 Turn | committed → input_accepted → turn_start。若立即请求对话模型，随后为 step_start → Effect.model |
| 受理追加指导 | committed → input_accepted。仅更新 State 时 committed.entries 为空。稍后指导进入 History 时不再发送 input_accepted |
| 同一 RequestId 和相同输入 | 按需 load 后仅发送 input_accepted，携带原 Receipt，不再发布 committed、turn_start 或模型请求 |
| 输入无效、超限、同键异内容或正在取消 Turn 时收到新任务 | input_rejected，kind 分别为 invalid_input、input_too_large、request_conflict 或 cancelling |
| 首次受理前无法取得必需指令 | input_rejected，kind 为 discovery。标明不可读的来源，不派发模型请求 |
| 查询回执失败，或明确未发布且停止重试 | input_rejected，kind 为 storage。查询失败只说明本次无法受理，不能推断原请求是否已生效 |
| 受理提交结果未知 | 等待核实，不提前报告成功或拒绝。确认发布后按原顺序通知一次 |

两种受理事件都只随当前 prompt 交付，不写入历史。拒绝时提供脱敏说明，不创建 Turn，也不结束已有 Turn。重复的存储确认和重新打开 Thread 都不产生回执事件。订阅者按 ThreadId 和 Receipt.entry 关联同一条消息。entry 等于 turn 表示该消息是起始消息，只有 turn_start 通知本次新轮启动。

## 执行快照

State.execution 保存完整恢复入口，可引用已提交的系统声明、临时执行日志的已提交前缀和已发布 Blob。无需读取上一份快照。null 表示没有已发布的在途执行。首次发现和待确认提交等瞬态工作仍须结合 ThreadStatus 判断。execution.turn 保存当前轮的起始 EntryId。仅在独立压缩尚无活跃 Turn 时可为 null，此时 steering 为空。活跃 Turn 的身份、steering 和剩余预算由 model 与 tools 共享。即使起始消息已被[压缩](0005-context.md#选择压缩范围)，取消、追加指导和结束仍沿用原 turn，无需补入窗口之外的任务原文。steering 按受理顺序保存待注入的完整 user Entry，默认为空。阶段切换、退避和摘要请求沿用该列表。以下是语义字段，不要求在每个调用中重复存储。

| 分支 | 恢复所需信息 |
|---|---|
| model | 准备阶段保存待处理的任务及预算。请求确定后保存 CallId、请求用途、模型与绑定、cutoff（EntryId）、配置版本、系统指令和工具声明快照、生成选项、输入消费边界、attempt、[重试策略](0002-model.md#modelerror-与-retrypolicy)、剩余普通重试次数、溢出恢复标记与可选 retryAt。重启按[模型请求恢复规则](0004-storage.md#独立压缩的恢复)区分独立摘要和轮内请求 |
| tools | Assistant EntryId、按 CallId 记录的调用状态、取消意图。并行度、Hook、Code Mode 和连续中断计数均隶属该批次 |

声明中既没有对应状态也没有已交付结果的调用为隐式 pending。before 保存待决前置钩子的身份和原始参数，running 保存执行意图、最终参数、绑定、重放策略及恢复进度，after 保存实际参数、真实结果和待决转换，completed 保存已确认但尚不能按序交付的最终值或拒绝。结果已作为 tool_result 消息提交后不再复制。脚本状态依 [0003](0003-tools.md) 保留在父调用内。

## 提交与事件顺序

同一实例最多拥有一个存储交换。回执查询、普通提交和提交结果核实互斥。内核暂存可重算的进度，在[持久化边界](0004-storage.md)发布原子 Commit。无 Store 时在内存立即确认。

- 收到 commit 后，宿主暂存后续普通 Input，按到达顺序保留，优先送回对应提交的确认。队列满时施加背压，不能丢弃已接收的事件。绕过此约定调用 step 时返回忙，投递内容仍归调用方，不能当作已受理。
- 确认必须匹配当前 Ticket、预期 Position 和实际结束位置。确认丢失时按原字节核实。重复确认不得再次发布结果。
- 明确未提交时可重试同一变更集。结果不明时进入 waiting，先核对存储中的提交位置。不能回退到内存模式，也不能把未确认的动作当作已执行。
- 取消和完成按内核接受 Input 的顺序裁决。已发出的提交不能被撤销。排在结束提交之后的输入在确认后开始新 Turn；提交失败时先解决该提交，再处理排队的输入和结果。

## Turn 如何推进

[执行环境绑定](0004-storage.md#执行环境绑定)在一次执行期间固定，model 和 tools 共享。只有在 idle 且没有待确认提交时，宿主才可[替换 env](0006-host.md#替换执行环境)。首次发现期间、等待钩子、退避和独立压缩期间都不得切换。恢复时可以重建同一目标的资源。替换环境不属于 Thread 偏好，也不新增 Input、Effect 或 Entry 类型。

原生接口将上述 cancel 拆为 cancel 和 cancel_compaction 两个标签，共 16 个 Input 标签。resume_binding 使用原 Ticket 和宿主时间。它只推进对应的等待槽位，重复、过期或绑定仍离线时不产生输出。绑定目录由宿主独立更新，更新目录本身不会派发工具。

ThreadStatus 只有 idle、running、waiting。进行中的指令发现、模型请求、普通工具执行、压缩和退避都属于 running。压缩沿用 model 分支的摘要用途，结束后若有用户任务再继续对话，不启动后台压缩任务。需要等待工具钩子回执、恢复尚未执行的调用所需的绑定或核实存储提交时为 waiting。单凭外部操作结果未知不得进入 waiting。waiting 不冻结整个 Thread，仍可接收匹配的结果。若有不依赖该钩子的并行操作，它们可以结束并保存结果。提交期间遵守上一节的顺序。

| 当前阶段 | 收到的事实 | 下一步 |
|---|---|---|
| 空闲 | 新输入 | 先校验输入并核对 RequestId。若需首次发现，发出 Effect.discover 并等待匹配的 Input.discovered。材料就绪后同一次提交保存 user Entry、受理归属和 model 快照 |
| 工具批次 | 等待写入路径的指令检查 | 保留最终参数，核对发现回执后才可提交执行意图。迟到或失配的回执不能触发写入 |
| 独立压缩中，无活跃 Turn | 第一条新输入 | 立即提交起始消息和 execution.turn，确认后发 input_accepted、turn_start。继续原摘要，暂不派发对话请求 |
| 准备 | 指令、预算和必要的压缩就绪 | 将指导和所需的系统基线或差量追加到历史，与新对话请求快照一起提交 |
| 模型响应中 | 流式增量 | 只展示进度，不能执行参数片段 |
| 模型响应中 | 成功终态，含工具调用 | 按 [RFC-0002](0002-model.md) 校验完整 Item 和调用批次，按工具的副作用决定提交时机 |
| 模型响应中 | 成功终态，无工具调用 | 若有已接受但未注入的指导，继续准备；否则提交本轮完成 |
| 模型响应中 | 失败、截断或取消 | 依据原因重试、压缩或结束；不执行被截断的批次 |
| 工具批次 | 单项结果 | 按下述规则收齐结果，所有调用配对后回到准备阶段 |
| 任意活跃阶段 | 匹配的取消 | 停止新业务派发，核对在途调用后结束 |

阶段属于内部进度，不增加公开状态。turn_end 记录和同名事件的 status 使用 TurnStatus（completed、failed、cancelled）。工具结果使用独立的 ToolStatus。每轮只提交一次 [turn_end Entry](0004-storage.md#turn-终态)，与 execution=null 同批确认后回到 idle。先通知 committed，再发同名 turn_end Event。恢复时读取记录，不重发事件。

### 独立压缩期间的输入

空闲时 compact 复用 model 分支，purpose 为 summary。独立压缩本身不创建 Turn 或对话 Step。摘要启动时固定所属轮次，独立压缩的归属始终为空。execution.turn 则跟踪当前用户任务，两者可以不同。

例如摘要请求 8 正在进行，先后提交 A、B。A 的起始消息 9 直接写入历史，回执为 (9,9)。B 的消息 10 保存在 execution.steering，回执为 (10,9)。两次受理均等待各自的提交确认，无需等待摘要完成。重投相同 RequestId 只返回原回执。

压缩结束时若没有活跃 Turn，回到 idle。若已有活跃 Turn，按[发布规则](0005-context.md#原子发布)保留 A，重新准备对话请求并注入 B。压缩失败或被单独取消时沿用原窗口，不能丢弃已受理的任务或再次发出 turn_start。

### 追加指导（Steering）

启动 Turn 的 user Entry 直接进入 History。之后的 prompt 归属当前轮，取消期间拒绝新输入。活跃轮等待发现或钩子时仍可追加指导。普通输入不能代替 discovered、hook_resolved 或 transformed。

1. **受理**时分配 EntryId，固定 timestamp、turn、可选 requestId 和内容。将完整记录存入 execution.steering，按[存储契约](0004-storage.md#追加指导的持久化)确认后返回 Receipt。此时该记录尚未进入 History，不改变在途请求。
2. **注入**发生在下一次新对话请求的提交边界。先补齐上一条回复及其工具结果，结果按调用声明顺序排列。再按受理顺序追加指导。同一 Commit 清空已注入的指导、固定新 cutoff 和请求快照，确认后才能派发。原样重试、预算预演和摘要请求均不消费指导。
3. **收尾**时，有待注入指导的 Turn 不能成功结束。若失败或取消，将剩余指导按原序追加到历史，与 turn_end.unprocessed 和 execution=null 一起发布。终态通知列出这些 EntryId，不自动开启新轮。已经进入对话请求快照的指导不再列为未处理。

例如，起始消息 1 和完整系统声明 2 随请求 3 提交。推理期间受理指导 4，随后助手消息 5 声明调用 6，工具结果为 7。系统声明未变时，下一次请求确认后的消息顺序为 1、2、5、7、4。cutoff 为 4，按历史顺序读取即可恢复。

### 工具批次与并发

一个 Step 包含一次完整对话响应及其产生的工具批次和结果。没有调用时可与 Turn 终态一次提交。按 [RFC-0003](0003-tools.md) 决定并发，每个调用独立占槽。History 按提交顺序追加，模型历史按声明顺序配对，脚本按实际交付顺序恢复 Promise。

例如 A、B 同时读取，B 先完成。若 B 的结果已随其他事实提交，恢复后只补 A。若 B 尚未提交，允许重读。两种情况下下一次模型输入都先呈现 A、B 的完整结果，再呈现排队指导。任何依赖 B 的写入派发前必须先提交 B。

## 取消与恢复

CancelTarget.compaction 仅匹配仍在进行的独立压缩，使用 compaction_start 给出的首个 CallId。确认取消后停止当前摘要尝试或退避，丢弃候选，保留后续受理的 Turn。迟到的取消不能影响新请求。轮内压缩随所属 Turn 一起取消。

CancelTarget.turn 按以下规则收尾。

1. 取消必须指向当前轮的起始 EntryId。若该轮仍在等待独立压缩，也停止这次压缩。重复取消不重复派发。接受取消后不再发起模型请求、业务重试或新工具调用。将取消意图、失效的钩子请求与在途调用身份一起提交。确认后通知宿主停止计时器、撤销钩子并取消在途操作，包括该轮的发现请求。
2. 对已记入历史但未派发的调用补齐取消结果。已完成的结果保持原样。取消请求本身不能证明外部操作未生效。
3. 宿主停止在途工作，按原 Ticket 返回已知结果。能确认取消时记录 cancelled。宿主失去结果来源或恢复时只剩可能已执行的副作用意图，按 [RFC-0004](0004-storage.md#哪些操作可以继续) 记录 interrupted。保留诊断，不将取消意图当作工具已停止的证据。
4. 可确认无副作用的读取和模型流可在本地关闭尝试并忽略迟到结果。所有调用配对后提交取消终态。取消 Turn 期间拒绝新输入，发出 input_rejected，kind 为 cancelling。旧 Turn 的钩子回执、计时器及流式事件不能推进新 Turn。
5. restore 只从已提交位置重建状态，先校验绑定、当前能力及已有结果，再按操作类型决定恢复动作。跨实例的操作与尝试 ID 不得复用给其他请求。恢复到取消中时仅收尾，不重放工具或恢复脚本运行。工具可为 interrupted，所属 Turn 仍以 cancelled 结束。

## 动态配置

configure 将补丁应用到 [State.config](0004-storage.md#配置快照) 中的当前显式偏好。修改或清除覆盖项后整体验证，成功变更递增 config.revision 并原子发布完整偏好。清除某项后恢复该项的继承关系。失败时保留原状态和版本。配置变更本身不创建 Turn 或历史记录。

当前 ConfigPatch 用 binding 接收宿主已解析的模型绑定，inherit 与默认绑定一起清除模型覆盖。reasoning、reserveTokens 和 keepRecentTokens 可在同一次补丁内更新，clear 按字段名清除覆盖。省略保留原值。空补丁、重复清除、同一字段既设置又清除、reserveTokens 为零时拒绝整次操作。keepRecentTokens 可为零。maxOutputTokens 由 SDK 的模型绑定提供，不写入 Thread 偏好。

disabledTools 按完整工具名整体替换当前 Thread 的停用列表，最多 1024 项，每项为 1 至 256 字节的 UTF-8 名称，不允许重复。传入空数组或通过 clear 清除后仍受宿主提供的能力范围限制。停用 execute 会阻止尚未执行的脚本子调用。

配置确认后按原 Ticket 撤销等待中的前置钩子和写入前路径发现。随后提交受影响调用的 unavailable 结果或脚本拒绝记录。未受影响的并行槽位不重发。若在两次提交之间重启，使用已确认的配置收尾，不重新请求已撤销的钩子。已运行的调用仍等待真实结果，不能跳过后置转换。

模型、推理强度和指令在下次请求生效，预算在下次构建窗口时生效。执行中的请求保留原配置。停用工具立即阻止尚未执行的调用，并使相关前置钩子回执失效。已发往宿主的动作由宿主在真正执行前重新检查权限，内核不能追溯撤销已经发生的副作用。脚本保留原绑定用于确定性重放，原绑定不授予执行权。恢复要求宿主重新提供绑定和当前限制。

## 验收

- 流式输出最后一个分片之后、结束判定之前追加输入，仍在本 Turn 处理一次。
- 同一事件序列在内存宿主下两次运行，得到同序的 CallId、参数及终态。
- 取消 A 后启动 B，再收到 A 的结果或取消请求，B 保持不变。
- 改参沿用同一 Ticket。到达 after 阶段后，迟到的 hook_resolved 不能代替 transformed，子调用回执不能完成父调用。
- 工具停用与前置钩子交错时，旧回执不能触发已经停用的工具。
- 输入回执丢失并跨压缩重启，使用相同 RequestId 重发得到原 Receipt，内容变化时报冲突。
- 首次发现尚未完成时不返回受理成功。重投已受理的相同输入直接复用回执，无需再次发现。
- 同键异内容和回执查询失败各返回一次 input_rejected。Busy 和未知提交均不提前拒绝。核实已发布后只发一次成功回执。
- 独立压缩退避期间受理第一条新输入，分块或重试后用首次 CallId 取消压缩。任务继续，迟到的取消不能终止该轮。
- 结束提交尚未确认时到达新输入，确认后只创建一个新 Turn。重复提交确认不会再次派发模型请求。
- 模型请求进行中受理指导，工具结果写入历史后注入。Turn 结束、重启或分叉后，对话仍按原物理顺序投影，不依赖已清空的 Execution。
- 压缩期间追加两条指导，下一次请求按顺序各包含一次。模拟请求重试后 History 不增加重复输入。
- 两个读取逆序完成，分别在第一个结果提交前后重启。未提交项允许重读，已提交项不再读取，历史结果按声明顺序各出现一次。
- 外部调用已生效但回执丢失时取消并重启。恢复后只提交一次 interrupted 结果，再完成取消。迟到回执不改变终态，调用次数为一。
- 在构建候选状态和 Output 切片的各分配点注入失败，验证上一状态仍可用，宿主未收到部分事件或动作。
- 同一提交先报告未知、再核实成功并收到迟到确认，只有一次 committed，且先于依赖它的终态和动作。
- 仅改变 Execution 或配置的提交产生空 entries 通知。物理换段、压缩和重新打开均不重复发送旧消息或计费。
- 流式增量可只产生 Event。交错的 Event 与 Effect 保持原序，订阅回调不能重入或重复派发。
- 同一 prompt 的提交确认重复到达时只发一次 input_accepted。显式重投相同 RequestId 后再发一次相同回执，历史仍只有一条输入。
