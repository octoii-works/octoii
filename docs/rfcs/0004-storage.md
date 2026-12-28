# RFC-0004 · Active Segment、原子提交与故障恢复

**Approved · 2026-12-27 · [系列索引](0000-architecture.md)**

每个 Thread 以 State 为唯一提交点。Segment 按行保存长期 Entry，运行中的 execute 使用临时增量日志。Commit 是一次逻辑存储请求，不作为历史记录落盘。没有 Store 时在内存中按相同边界确认，关闭后不保证恢复。

## 原生布局

```text
threads/<thread-id>/
├── state.json
├── segments/
│   ├── 000001.jsonl
│   ├── 000002.jsonl
│   └── 000003.jsonl
├── executions/
│   └── 42.jsonl
├── blobs/
└── outputs/
```

state.json 指定唯一的 Active Segment 及其已提交字节边界。仅当前段允许追加。先前已发布的段只读封存，编号更大的文件不能证明切换成功。每次成功压缩创建下一代，段号递增且检查溢出。正常恢复只加载 State、当前段已提交前缀、仍被引用的执行日志前缀和必要附件。查旧回执、[历史检索](0005-context.md#历史检索)和离线回收可以读取封存段。

## Commit 与 Entry

```zig
pub const Commit = struct {
    expected: ?Position,
    state: State,
    entries: []const Entry,
    execution_records: []const ExecutionRecord,
    blobs: []const Blob,
};

pub const Position = struct {
    revision: u64,
    segment: u32,
    offset: u64,
};
```

首次创建时 expected 为 null，要求目标尚未发布。首份 State 的 revision 为 1。之后每次发布都在同一 Thread 内加一，检查溢出。纯状态更新也递增 revision，重试同一候选不重复递增。revision 与配置版本、EntryId 和 CallId 相互独立。

### State

state.json 仅包含以下八个顶层字段。所有字段均需写出。

| 字段 | 语义 |
|---|---|
| version | 存储格式版本 |
| id | ThreadId。创建时间可从 UUIDv7 提取 |
| position | revision、segment、offset，标识当前已发布边界 |
| nextId | [共享分配器](0001-thread.md)下一可用值，高于所有已分配身份 |
| updatedAt | 宿主注入的 Unix 毫秒时间，供最近活动排序。构造候选时固定，重试沿用，不参与裁决提交顺序 |
| usage | Thread 累计用量，含费用和完整性标记。当前上下文用量单独估算 |
| codeStore | 不可变 JSON Blob 引用，空集合写 null |
| execution | 当前执行的恢复入口，可引用当前段 Entry、Blob 和执行日志。空闲写 null |

### Entry

entries 可以为空。原生格式每行一条完整的 UTF-8 JSON Entry，包含结尾 LF。一次 Commit 可发布多行。五种 Entry 共用 id、timestamp 和 type。具体类型的字段直接置于外层，不增加 data 包装。

- id 为稳定的 EntryId。timestamp 为宿主注入的 Unix 毫秒时间，按 JSON 整数表示，在创建记录时固定。重试同一提交、恢复、压缩或分叉复制既有记录时保留原 id 和 timestamp。新生成的摘要和配置基线使用新身份和时间。时间相同或时钟回拨不改变记录顺序与去重依据。State.updatedAt 单独表示 Thread 最近活动时间。
- type 为 message 时，完整对话对象嵌套在 message 中。role、content 以及该角色的模型、调用或用量字段属于内层。id、timestamp、turn、requestId 均为记录元数据，不在 Message 中重复保存。
- user、assistant 和 tool_result 的外层均须有 turn，值为本轮起始 user EntryId。起始消息的 turn 等于自身 id，追加指导沿用原 turn。工具结果的 message.callId 仍用于配对具体工具调用。只有 user 可以携带可选 requestId。
- system 消息、config 和 compaction 不携带 turn。turn_end 必须指明 turn，usage 仅在归属某轮时携带。保留的记录沿用原归属，即使起始消息在封存段中，也不依据相邻记录推断或改写 turn。

| Entry 类型 | 长期事实 |
|---|---|
| message | 嵌套一条完整的 [Message](0002-model.md)，按角色保存上述外层元数据 |
| config | configRevision 与 Thread 显式偏好差量。按物理顺序恢复，新段保存完整偏好基线和当前配置版本，不复制宿主配置文件 |
| compaction | 新段起始的 Markdown 摘要及内核记录的来源和继承信息。retained 表示沿用的消息数 |
| turn_end | 每轮的最终处置，独立于模型消息和运行时事件 |
| usage | 一次未产生 AssistantMessage 的模型尝试的用量与费用 |

### Turn 终态

每个已受理的 Turn 恰好追加一条 turn_end，与最后的消息或处置及 execution=null 一起发布。turn 引用启动用户消息的 EntryId，终态记录另分配自己的 EntryId。status 为 completed、failed 或 cancelled。按受理顺序将未处理用户 EntryId 写入 unprocessed，空时可省略。失败时可附脱敏的 errorMessage。waiting、单次请求失败、工具结束、压缩和追加指导都不单独结束 Turn。

最新的本线程 turn_end 给出最近终态。execution=null 只表达空闲，不能据此推断成功。正在执行的输入归属保存在 Execution，结束后按 turn_end 查找。turn_end 不汇总额外用量。

示例省略版本和非关键字段。用户 Entry 为 1，模型调用为 2，助手 Entry 为 3，终态 Entry 为 4。跨语言 u64 使用十进制字符串。

```jsonl
{"id":"1","timestamp":1798421292987,"type":"message","turn":"1","requestId":"client-7","message":{"role":"user","content":[{"type":"text","text":"Hello"}]}}
{"id":"3","timestamp":1798421293007,"type":"message","turn":"1","message":{"role":"assistant","content":[{"type":"text","text":"Hi"}],"stopReason":"stop"}}
{"id":"4","timestamp":1798421293017,"type":"turn_end","turn":"1","status":"completed"}
```

对应两次提交后 state.json 的节选如下，offset 包括三行的 LF。

```json
{"position":{"revision":"2","segment":1,"offset":"400"},"nextId":"5","execution":null}
```

### 非消息用量

usage Entry 按模型尝试记账，包含自身 id、模型请求的 callId、从 1 开始的 attempt、model、purpose（conversation 或 summary）、status 和 [usage](0002-model.md#usage-与-cost)。若属于某轮则附 turn。独立手动压缩省略 turn，无需创建虚假轮次。status 取 completed、failed、cancelled 或 interrupted，描述该次请求的结果，不代表整个 Turn 或压缩是否成功。

以下示例为独立摘要调用失败，服务仅报告输入量和费用。

```jsonl
{"id":"49","timestamp":1798421293467,"type":"usage","callId":"48","attempt":1,"model":"example/model","purpose":"summary","status":"failed","usage":{"input":"1200","cost":{"source":"provider","total":0.003}}}
```

- 在尝试收尾时写入一次，与累计 State.usage 及重试安排、结束处置或压缩进度原子发布。按 ThreadId、CallId 和 attempt 去重。累计快照、流式增量、迟到终态与确认重投不得产生重复记录。未派发的请求不计量。已派发但没有任何用量数据时 usage 为空对象，标记累计值不完整，不补零。
- 分块摘要每次尝试独立记账，即使候选最终丢弃也保留已发生的消耗。若最后一次用量与切段同时提交，记录只追加到新段的 compaction 之后。此前已确认的明细留在原段，不随窗口迁移或分叉复制。
- 工具自身用量仍归 ToolResultMessage。usage Entry 不参与模型投影、摘要输入或当前上下文用量校准。恢复从 State.usage 读取累计值，不再累加已提交明细。

## Store 契约

Store 提供 load 和 commit。内核负责构造内容、解释状态与决定恢复动作，宿主负责实际 I/O、独占写权和持久发布。

| Effect | Result | 契约 |
|---|---|---|
| load | loaded | 按 Thread 和 Ticket 请求最新 State、段或执行日志的固定范围字节、附件或 RequestId 回执。区分缺失、过期、不可读和损坏 |
| commit | committed 或 commit_failed | 提供预期 Position、候选 State、追加或切段的 Entry、执行记录及新增 Blob。原子比较并发布。确认返回匹配的 Ticket、基线和结束 Position。失败区分明确未发布与结果未知 |

offset 是从段首到已确认边界的 UTF-8 字节数，包含末尾 LF。段内追加后位置增加整行字节数；切段后位置指向新段首批末尾。Position 不重复写入每一行。每个 Thread 同时只有一个写者和一个存储交换。失去写权立即停止修改、截断和派发，即使看到相同内容也不能代替新实例确认。

每次确认只产生一条 [committed 通知](0001-thread.md)，以本次结束 Position 标识发布边界。通知只携带公开 Entry，无法单独用于重建 Execution。存储恢复从 State 开始。

## 提交边界

能合并的相邻边界共享一个 Commit。可丢弃的进度暂存在内存；不可安全重放的依赖必须先发布。一次推理的任何残缺调用都不允许派发。

| 边界 | 同批必须可恢复的内容 |
|---|---|
| 接收输入、配置变化 | 用户 Entry 或配置、回执归属、未注入的指导、受影响的钩子和当前快照 |
| 模型请求发出前 | model 快照，含请求边界、指令、绑定、输入消费、尝试与退避预算 |
| 顶层只读调用与脚本纯计算 | 可不逐项提交。若完整模型回复也尚未提交，崩溃后从已确认的模型尝试恢复，计入重试预算 |
| 持久 execute 启动、子调用派发与结果交付 | 依次确认[脚本启动输入、累计声明数和有序交付记录](0003-tools.md#重放协议)。子调用的只读结果同样先确认再交付。记录追加到父调用的临时执行日志，Execution 只引用其已提交边界 |
| 可恢复 Hook 挂起或副作用派发前 | 完整声明、实际参数、绑定与重放策略、依赖的读取结果、脚本交付前缀和 before 或 running 状态 |
| 不可安全重放的调用返回 | 先提交真实结果，才能交还脚本、启动后续动作或执行 after 转换。可与终态或下一请求合并 |
| 工具批次完成 | 按声明顺序配对的结果与下一份 model 快照。已有结果不得同时长期保存在执行槽中 |
| 取消或完成 | 取消时先保存取消意图和在途调用身份。全部收尾后原子提交最终消息或处置、turn_end 和 execution=null |
| 压缩 | 一次发布下一代完整窗口及最新快照 |

模型退避复用 model Execution，不增加 Entry 类型。决定重试时提交下一次 attempt、已扣减的剩余次数和 retryAt（宿主注入时间计算的 Unix 毫秒时间戳）。提交确认后才发布 retry_start 和 timer。恢复时有 retryAt 表示仍在等待，只等剩余时间，到期直接继续，不重复扣减。唤醒后先提交清除 retryAt 的请求快照，再派发 model。迟到、重复或取消后的唤醒不得触发请求。

已确认待派发或在途的请求在重启时按中断处理，消耗该次尝试，不能复用旧 Ticket。若完整响应已提交则继续后续处理，不重发。溢出恢复标记必须在强制压缩开始前随提交保存，切段或重建请求时沿用。

ToolUpdate 不进入 Entry 或 Execution，不触发 Commit，恢复时不回放。按上述边界保存 ToolResult 的必要投影和交付依据。模型流式分片和仅可重算的中间状态无需单独提交。例如一次普通对话只需两次提交；一次模型回复请求三个顶层并行安全读取，随后模型给出最终回答，若无中途指导、Hook 或重试，合计三次提交。

## 发布与确认丢失

1. 在独占写权下核对完整 expected Position。创建时先持久化 Thread 目录。候选 State、各追加范围和附件须有编码、长度和数量上限。保留候选原字节直到确认。
2. 发布新增不可变 Blob，追加 Segment 的 Entry 和各执行日志记录，或创建不覆盖现有文件的新段。同步变更文件及新增目录项。所有候选引用必须先可恢复。
3. 在同一目录完整写入临时 State 并同步，原子替换 state.json，再同步父目录。确认后才发布 committed、释放依赖动作和回收旧资源。数据库等宿主可以用等价事务实现。读者按一次获取的 State 限定读取范围。
4. 确认丢失时先核实，禁止盲目追加。若仍是原基线，排除未决写入并清理未发布尾部后才可重试。若是目标 Position，逐字节核对候选 State 和新增范围、验证附件并确认持久性。相同长度或 revision 不能代替内容核实。其他状态或失去写权时停止。重复确认只生效一次。
5. 重启按有效 state.json 恢复。持有独占写权并排除未决写入后，仅可截断越过已确认 offset 的尾部，即使尾部是完整 JSON 行。未发布的新段和孤立日志不得进入历史。缺失或损坏的 State、未知版本、已确认区解析失败、文件短于声明位置、边界不在行尾或缺失必需附件时停止并保留现场，不按文件编号猜测。未完成首次发布的目录不可当作已创建的 Thread。

## 临时执行日志

每个持久 execute 使用 executions/<CallId>.jsonl。按[重放协议](0003-tools.md#重放协议)逐行追加启动材料、子调用、交付与处理确认。State 中的父调用只保留必要的调度状态和日志字节偏移，偏移与 Segment offset 独立。日志追加也必须通过 State 发布。恢复只重放已确认前缀，不重发已确认的副作用。

父 execute 的真实结果及成功时的 Store 引用一起发布。若尚待后置转换，真实结果先进入执行槽，最终按序追加 tool_result。仅当已确认 State 不再依赖日志且没有读者时才能删除。清理中断留下的孤立日志不触发重放。

## Code Mode Store

[脚本键值数据](0003-tools.md#code-mode-store)以完整 JSON 对象编码为不可变、按内容寻址的 Blob。State.codeStore 仅保存引用，空集合为 null。下例为字段节选，size 为实际 JSON 字节数，摘要仅作示意。

```json
{"codeStore":{"blob":"<digest>","size":"15"}}
```

仅成功且有效键值变化的 execute 生成新快照。相同内容复用已有 Blob。未修改、失败或取消时沿用旧引用，删除最后一个键时置 null。JSON null 作为值保留。启动日志固定脚本开始时的引用，恢复时复用该基线重建局部变更。结果与引用通过同一次 State 替换生效，确认丢失不单独补写。后置钩子不修改 Store。

恢复直接读取并验证引用，不扫描历史键值变更。切段沿用引用。分叉将当前快照作为必要附件独立发布，之后父子各自更新。旧 Blob 仅在所有已发布依赖、活跃读者和提交候选均解除引用后可回收。

## 压缩与分叉

compaction.summary 为一份完整的 UTF-8 Markdown 字符串。外层仍使用 JSONL，换行按 JSON 字符串转义。以下示例省略来源和继承范围元数据。

```jsonl
{"id":"128","timestamp":1798421293007,"type":"compaction","summary":"## Goal\nFix the build.\n\n## Progress\nThe patch is uncommitted.\n\n## Next Steps\nRun `zig build test`.","retained":24}
```

只保存摘要正文。请求投影中的包装、模型生成的逐条引用和独立 Markdown 文件均不需要。大型正文可沿用 [Blob 机制](#blob-与工具输出)，读取后仍按同一字符串处理。State 不重复保存正文。当前摘要由已发布的活动段确定，旧段的摘要只供历史查阅。

压缩只在完整上下文边界进行。构建临时新段，第一条 Entry 是 compaction，随后写入 config 基线、完整 SystemMessage 和保留的消息。保留最近一条本线程 turn_end 及仍需查询未处理输入的终态和对应原文。沿用原 ID 去重，不重复通知或计费。较早终态的 turn 可引用封存段的起始消息。必要的 Execution 留在候选 State 中。

压缩和分叉都将系统声明的差量折叠为完整基线，不再复制已折叠的差量。保留的 user、assistant 和 tool_result 从已提交记录复制，沿用原文、EntryId、timestamp 和适用的 CallId。不得将[请求投影](0005-context.md#消息投影边界)写回新段。新生成的摘要和基线获得新 ID。nextId 不回退，cutoff 指向新段可重建的请求边界。物理记录顺序优先于 ID 大小。

发布前重新核对旧 Position 和压缩基线。并发指导只注入一次，影响候选的变化使其失效。新段同步完成后通过 state.json 切换，确认前保留旧段。中断后仅认 State 指向的段。历史按来源和 EntryId 去除继承副本。

State 持有 [Thread 累计用量](0002-model.md#usage-与-cost)，区分实报、估算和不完整标记。摘要尝试只计一次，切段和恢复不重复累计继承消息。分叉从零累计。

仅允许从空闲且已确认的最新完整上下文分叉。子 Thread 以新 UUIDv7 发布自己的第一段，带入当前摘要、配置、系统基线、有效消息、必要附件及分配器上界。继承消息保留原 ID，不读取旧段，不继承父写权、运行中任务、输入幂等命名空间或用量基线。继承的 RequestId 不参与子 Thread 去重。子端继承显式偏好，不把父端终态或未处理指导当作自己的任务。仅有摘要也允许分叉。分叉不回滚工作区。

## 恢复与副作用

先读取 State 中的 nextId 和 execution，再按 Position 加载当前段的已确认 Entry，恢复配置偏好、最近终态和未处理输入。按 [0005](0005-context.md) 建立窗口。只恢复必要的脚本交付前缀，不通过历史调度事件重建执行栈。校验当前工具、模型和宿主绑定。已提交的系统声明不能扩大宿主能力。尚未开始的操作缺少必要绑定时可等待恢复或明确报告。已提交执行意图的调用按下表收尾。

### 哪些操作可以继续

首先核实所有结果不明的 Store 提交。依据已发布状态逐个判断调用，优先复用已提交的结果。工具声明、排队或等待前置钩子均不等于执行意图。running 意图确认后，即使在真正派发前崩溃，也必须按可能已经执行处理。未落盘的进度、部分输出、连接断开或文件现状都不能证明执行结局。

| 持久现场 | 恢复行为 |
|---|---|
| 前置钩子尚未返回 | 重新呈现同一请求，核对绑定和尝试身份。不能用旧回执执行改写后的参数 |
| 已提交带工具调用的完整对话回复 | 恢复原调用批次。不得再次请求模型生成该批调用 |
| 流式请求中断 | 不执行残缺的调用。按 [RFC-0002](0002-model.md) 的尝试身份、配置和剩余预算恢复 |
| 已提交实际结果，尚未完成结果转换 | 按 RFC-0003 仅恢复结果处理，绝不重跑工具 |
| 已可交付但尚未按序写入历史 | 从结果槽复用。待前序项结束后，一次提交连续结果、写入位置和槽位释放 |
| 脚本子调用的交付记录已保存 | 按 [RFC-0003](0003-tools.md) 的交付顺序重放。未写入顶层历史不代表子调用未执行 |
| 尚未开始的调用 | 按当前绑定、准入和钩子规则继续。未经持久化的顶层安全读取也可按原策略和当前能力重算 |
| 已有执行意图，无结果，记录与当前声明均为 safe | 核对绑定、契约及当前能力。满足条件且未超过连续中断限制时用原实际参数恢复，保留 CallId，递增 attempt 并先提交。execute 仅按已确认前缀重放，子调用分别判断 |
| 已有执行意图，无结果，任一策略为 unsafe 或无法证明仍可安全重放 | 按原调用提交 interrupted，禁止自动派发。包括 write、edit、shell、默认外部工具和 MCP 工具，以及原绑定缺失、失效或不兼容的调用 |

interrupted 是该次工具调用的终态。诊断码为 interrupted，说明操作可能已部分或全部执行，建议再次操作前先检查实际状态。可保留已持久化的部分输出供展示，必须标明不完整。禁止据此构造成功的结构化返回值。恢复生成的结果与普通结果共用原调用身份、提交及配对流程。再次重启复用该结果，过期回执无效。不新增 unknown 状态、核实 Effect 或查询外部操作的协议。

取消意图优先于所有恢复执行分支。取消中的 Turn 不重发模型请求、工具调用或脚本。复用已确认结果，未开始的调用按 cancelled 配对，可能已执行而结局不明的副作用按 interrupted 配对。全部收尾后发布一次取消终态。

### 连续中断上限

参考 [Pi Durable 的连续中断限制](https://github.com/earendil-works/pi/blob/5af5d4a76c24dbf1b3113a935a44be307083e45f/packages/durable/docs/spec.md#L2609-L2615)。工具恢复默认 restartLimit 为 5，不增加用户配置。按逻辑调用分别在 Execution 中保存连续中断次数。每次恢复发现可安全重放的执行在相同进度处中断时计一次。第五次直接提交 failed 结果和 restart_limit 诊断，不再运行该调用。unsafe 首次中断即按 interrupted 结束。

计数与恢复决定同批确认，确认重投不重复计数。只有已提交的实质进展（如新的子调用结果已交付并处理）才清零。单纯增长 attempt 或 revision、重复写入相同进度、回放旧前缀均不清零。仅等待已知依赖、未开始执行或正常恢复挂起不计中断。模型请求的尝试与重试预算仍按 RFC-0002 独立处理。

## Blob 与工具输出

顶层调用将最终 content、status、诊断、工具用量及需长期保留的展示详情写入 tool_result 消息。尚待转换的实际结果和未按序交付的并行结果随 Execution 保存。Code Mode 子调用的有效值或拒绝原因写入临时执行日志。重放复用已确认的交付值，不能靠重新解析展示文本还原。子调用不单独生成模型消息。output 和 structuredOutput 中相同的大型内容可以复用同一 Blob。

- 大型文本、参数和结果可以用 { blob, size } 引用代替内联内容。建议以 16 KiB 为初始内部阈值，按编码字节计量。图片始终外置，引用带格式与尺寸。同一 Thread 下按 BLAKE3 内容寻址去重。Execution 多次引用同一结果只保存一份字节。
- 不维护跨 Thread 全局池或持久化引用计数。默认保留封存历史依赖的 Blob。删除 Thread 时一并释放。若实现离线回收，需要覆盖全部已发布引用、正在提交的候选和读者。缺失必需内容或校验失败必须停止相关恢复。
- execute 超出预览限制时可将完整文本保存到 outputs/，复用 Shell 的文件大小上限、路径核验、保留和清理规则。图片仍单独引用 Blob。
- Shell 在 outputs/ 流式写入，保存有界预览、实际文件路径、完成状态和到期依据。默认长期保留，用户配置 shellLogRetentionDays 仅影响之后创建的文件。仅在空闲、已过期且没有活跃窗口或脚本依赖时允许清理。核对文件身份、期限和读者，无法证明可删除时保留。需区分主动过期与损坏，具体过期凭据编码待定。
- 分叉复制所需的 Blob 和仍有效的输出，核实后再发布子目录，更新子目录内路径并沿用原期限。过期输出只继承预览及过期信息。父端清理不得影响子端。

## 验收

| 场景 | 预期行为 |
|---|---|
| 成功、失败、取消后分别模拟终态确认丢失 | 每轮仅一条 turn_end，与空闲状态同时可见；重新打开不重播终态事件 |
| 取消后又完成一轮并压缩 | 最近终态为 completed，前轮未处理指导仍可按原 ID 查询，不自动注入 |
| 空闲时手动压缩失败且有用量 | 仅写 usage 明细并更新累计值，不产生用户消息或 turn_end |
| 摘要含换行、引号和代码片段 | JSONL 始终一行一条 Entry，内联或 Blob 往返后正文一致，恢复不解析 Markdown |
| 分块摘要成功后切段确认丢失 | 每次尝试只计一次，重启不重复累计，分叉用量从零开始 |
| 同一轮追加指导后工具返回，随后压缩或分叉 | 非 system 消息保留原 turn、id 和 timestamp，按 callId 配对，requestId 只出现在用户记录上 |
| 时间戳相同或回拨 | 按物理顺序读取，不按时间去重或改排 |
| 连续两次纯状态提交 | segment 和 offset 相同，revision 递增，旧确认不能完成新提交 |
| 两类日志均已追加但 State 未发布 | 恢复仅接受旧边界，不执行未发布记录 |
| Store 未变时连续提交 100 个子调用结果 | 复用同一快照引用，日志只追加新记录，State 不内联重放前缀 |
| 终态发布前后中断日志清理 | 发布前旧日志仍可恢复，发布后孤立日志不重放 |
| 空闲、仅执行进度变化、普通两次提交 | 最新快照独立可恢复，空 entries 合法，null 清除旧执行 |
| 追加、同步、改名前后中断或写满 | 只恢复完整旧版或新版，确认过的数据不丢失 |
| 相同位置、相同长度、不同字节 | 明确冲突，不能覆盖或释放动作 |
| 丢失确认、重复确认、旧写者延迟提交 | 核实原字节，失去写权时停止，绝不重复派发 |
| 截断 UTF-8、非法完整行、未知版本、越界字段 | 仅清理确定为未完成的尾部。其余保留并报错 |
| 逆序完成的安全读取、已确认写入、脚本交付中断 | 只重算可安全重放的未提交部分，保持结果和交付顺序 |
| unsafe 意图确认后分别在派发前、外部生效后中断 | 两种情况均返回 interrupted，不再次派发，不声称外部操作已成功或未执行 |
| 恢复中任一重放策略为 unsafe、未声明或找不到原工具 | 无已提交结果时以 interrupted 收尾；已有结果时原样复用 |
| 同一 safe 调用在相同进度连续中断五次 | 前四次各提交一次新尝试，第五次提交 restart_limit，重复确认不增加计数 |
| 取消未决 Shell 后重启两次 | 仅一条 interrupted 工具结果和一次 cancelled 终态，无重跑或永久等待 |
| 工具成功结果的 Store 确认丢失 | 先核实发布位置及字节；确认已发布后复用成功结果，不能改判 interrupted |
| 轮换时追加输入、切段确认丢失 | 指导不丢失、不重复注入，旧段不可变 |
| 十万条历史记录分布于旧段 | 正常恢复不读取旧段正文，记录当前段字节数及峰值内存 |
| 脚本成功后确认丢失，随后压缩、分叉并在子端删键 | 结果与变更同时恢复，重放不重复写入，父端保留该键，无需读取封存段 |
| 分叉后删除父 Thread | 子端独立恢复，不继承未决执行、父端去重键或无关历史 |
| 复用大型结果和图片 | Blob 无重复字节，缺失或被替换时不返回虚假成功 |
