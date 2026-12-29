# Octoii Coding Agent 实施路线图

[七份已批准的 RFC](rfcs/0000-architecture.md) 定义产品行为。此处记录代码组织、实施进度和验收顺序。[验收审计](ACCEPTANCE.md) 按条款列出可运行证据和待补齐的行为。

[审计矩阵](ACCEPTANCE-MATRIX.md) 保留 `b889bc7d` 的判定。[首轮复验](ACCEPTANCE.md#首轮修复复验) 关闭原 10 项失败断言。[第二轮宿主复验](ACCEPTANCE.md#第二轮宿主复验) 覆盖 NativeDriver 钩子、环境替换、Shell 进度背压和可选全文保存失败，离线探针增至 43 项。[第三轮复验](ACCEPTANCE.md#第三轮配置模型流与历史复验) 覆盖模型与预算偏好事务、请求配置版本、低层多块模型流、最近终态和跨段未处理指导查询，离线探针增至 49 项。[第四轮复验](ACCEPTANCE.md#第四轮工具停用与原生流复验)覆盖停用工具时撤销前置钩子、原生流事件交付及 Windows 和 Linux 交叉编译，离线探针增至 59 项。[第五轮复验](ACCEPTANCE.md#第五轮离线绑定与重连复验)覆盖离线绑定恢复、CLI waiting、共享连接重连及 Linux 目录同步修复，离线探针增至 62 项。[第六轮复验](ACCEPTANCE.md#第六轮跨进程-oauth-与浏览器复验)覆盖 Linux 目录同步、跨进程 OAuth 和 Chrome 中的 WASI 恢复。[第七轮复验](ACCEPTANCE.md#第七轮凭据来源与钩子复验)覆盖凭据来源优先级、SDK 自定义存储、重试与恢复时的端点核对，以及跨宿主钩子改参和转换。

[第八轮复验](ACCEPTANCE.md#第八轮背压与取消复验)覆盖持续流期间的控制输入、队列满载时丢失提交确认、同步观察者重入、旧实例回调隔离、共享文件系统的独立取消和技能扫描资源释放。

## 新版代码组织

保留一个 Zig Package 和一个公共库。使用者通过 `@import("octoii")` 访问 `src/root.zig` 选定的公共 API。每个模块以 `src/<name>.zig` 为入口，子实现按需放入 `src/<name>/`。例如 `model.zig` 定义模型接口，`model/responses.zig` 实现协议适配。小模块只需一个文件。

| 入口 | 职责 |
|---|---|
| `thread.zig` | 唯一的 Thread 状态机。轮次推进、调用调度与恢复共用状态转换规则 |
| `model.zig` | Model、Provider、协议编解码、流式归一化与用量 |
| `context.zig` | 系统提示词、窗口投影、预算与压缩计划 |
| `tools.zig` | 工具定义、Schema、注册、Hooks 与六个内置工具的行为 |
| `codemode.zig` | QuickJS-ng、工具目录、脚本值交付和确定性重放 |
| `env.zig` | ExecutionEnv、FileSystem、Path、Shell、输出捕获及指令与技能发现 |
| `storage.zig` | State、Entry、History、Commit、Blob 与 Store 契约 |
| `native.zig` | 基于 std.Io 的文件、进程、HTTP、磁盘存储和凭据实现 |
| `embedding.zig`、`abi.zig` | 版本化 JSON 驱动、C 与 WASI 句柄和缓冲区边界 |
| `mcp.zig` | 宿主使用的 MCP 客户端、连接管理与工具适配 |

共享身份与消息分别定义在 `ids.zig` 和 `message.zig`。模块直接导入所用定义，避免通过 root.zig 或 Thread 转发内部类型。模型、工具、上下文和存储模块只接收所需数据，不持有 Thread。工具负责解读模型参数，环境负责执行，例如 `tools/shell.zig` 调用 `env/shell.zig` 提供的接口。

CLI 和 C ABI/Wasm 是库的消费入口。高级 SDK 与低层宿主都通过同一个 [Thread.step](rfcs/0001-thread.md#input-与-output) 推进。网络、文件和进程 I/O 在 step 外执行。模块单测随实现放置，跨宿主场景复用 probes 中的驱动和固定样例。

## 新版实施顺序

先按新版契约重建核心，再逐项迁入已有实现和测试。保留已验证的 QuickJS-ng 和图像编解码构建，按新接口复用进程管理、输出捕获与 HTTP/SSE 处理。旧的持久事件、Journal 和检查点不进入新版依赖链。以下阶段按可运行行为验收，后文的历史记录不计入新版进度。

| 阶段 | 首要验收目标 |
|---|---|
| [x] 0 · 工程与基础类型 | 独立构建库并运行测试。验证 ThreadId、共享 ID 分配、Message 往返和分配失败时的资源释放 |
| [x] 1 · 内存对话 | [独立宿主](../probes/kernel.zig)用固定响应跑通两轮对话。[状态机测试](../src/thread/tests.zig)验证无 env、无 Store 下的回执、顺序、流式组装、追加指导、取消、迟到回送与分配失败后重投 |
| [x] 2 · 持久恢复 | [存储测试](../src/storage/tests.zig)验证 load、commit、确认丢失、8 MiB 换段、指导恢复、取消收尾和同一 RequestId 重投。[嵌入宿主](../probes/kernel.zig)覆盖无磁盘恢复 |
| [x] 3 · 内置工具 | [宿主验收](../probes/kernel.zig)覆盖内存与原生读写、批量编辑、回读、搜索、Shell、前后钩子和未确认副作用恢复 |
| [x] 4 · 模型接入 | [HTTP 与 SSE](../src/native/http.zig)、[协议测试](../src/model/tests.zig)、[退避恢复](../src/storage/tests.zig)和 [DeepSeek 实测](../probes/live.zig) |
| [x] 5 · 长对话 | [指令与技能](../probes/kernel.zig)、[独立压缩、恢复与分叉](../src/storage/tests.zig)、[长历史启动测量](../probes/window.zig)和 [DeepSeek 摘要回忆](../probes/live.zig) |
| [x] 6 · Code Mode | [QuickJS-ng](../src/codemode.zig)、[子调用调度](../src/thread/script.zig)、[执行日志](../src/codemode/log.zig)及[外部注册、乱序交付、恢复和原子提交验收](../probes/kernel.zig) |
| [x] 7 · 默认宿主 | [CLI 与默认驱动](../src/main.zig)、[离线终端和 MCP 测试](../probes/cli.py)、OpenRouter 实测编辑与恢复 |
| [x] 8 · 跨宿主验收 | [共享验收驱动](../probes/embed.mjs) 在 Zig、独立 C 程序与 WASI 上对照[同一任务](rfcs/0000-architecture.md#一条贯穿全系列的验收任务)，核对完整输出序列、派发次数和最终文件 |

[嵌入接口](EMBEDDING.md) 使用 ABI 3、JSON 2 和存储格式 1。11 个场景覆盖无存储对话、直接与脚本编辑、前置钩子中断恢复、确认丢失和并发修改。另验证二进制附件、内存增长、非法输入和分配失败重试。该阶段的首要验收使用固定模型与内存存储，其他跨宿主条款分别验收。

[Thread](../src/thread.zig) 支持内存与持久化两种对话路径。启用 durable 后由宿主在 step 外执行 [Store](../src/storage.zig) 的 load 和 commit，原生宿主可使用 [DiskStore](../src/native/store.zig)。提交前保留候选字节，确认丢失后核实原字节。只有确认成功才交付受理、模型派发及终态。恢复时核对已发布的原始系统说明和在途模型，未完成的对话请求在重新提交后以新 attempt 继续，最多重试五次。

持久化恢复按 State.compaction 和 from 读取当前窗口，64 MiB 和十万条记录的上限仅适用于加载范围。旧 RequestId 在窗口未命中时按需查找。图片和输出附件由宿主管理。上表仅标记各阶段的首要验收目标，下方详细条目在全部验收后勾选。

[ExecutionEnv](../src/env.zig) 已接入六个内置工具。原生 Shell 支持 macOS 和 Linux。当前通过完整模型快照声明调用，每批至多 32 次。HTTP 适配器在成功终态前组装流式参数。成功读取后补充目录指令，写入和编辑在前置钩子后按最终路径检查。写入协调使用共享文件系统实例的一把互斥锁。Phase 3 的勾选仅代表上表的验收任务，详细条目按完整 RFC 要求跟踪。

Phase 4 已通过 OpenRouter 上的 DeepSeek V4.1 Flash 1214 验证 Responses 流式、非流式和 Chat Completions 流式调用。三组各两轮，共 15 次请求，覆盖 read、edit、glob、grep、write 和跨轮回忆。测试使用合成数据，不向模型提供 Shell。Anthropic Messages、图像投影、快照冲突、断流、限流与退避恢复由本地样例覆盖。直连各厂商的端点尚未实测。当前只在传输层交付临时文本，完整响应才提交给 Thread。

[只读并发调度](../src/thread/reads.zig) 支持 read、grep、glob 混合并行，最多 8 项在途，含串行调用的顶层批次顺序执行。原生驱动的工作任务独立持有参数和结果，只有前台推进 Thread。[公开 API 测试](../probes/kernel.zig) 覆盖阻塞首项、逆序完成、32 项补位、钩子恢复、引导与压缩、取消和提交确认丢失。无钩子的单批读取加最终答复可在三次提交内完成。DeepSeek 实测在同一回复声明三次读取，调用 ID、结果顺序与最终答案均正确。

Phase 5 已接入 AGENTS.md 发现及 SKILL.md 单行元数据索引，技能正文由 read 按需读取。[压缩调度](../src/thread/schedule.zig)支持空闲和轮内请求，按完整步骤分块，只发布最终 Markdown 摘要和连续后缀。确认丢失时核对原字节，恢复时未发布的独立摘要按中断收尾。分叉仅继承最新摘要和有效对话。OpenRouter 的 DeepSeek 实测覆盖读取、编辑、回读、全量压缩、压缩中受理任务和指导，以及仅凭摘要跨轮回忆。

在本机 macOS arm64 ReleaseSafe 测量 320 轮合成任务，共 84,016,198 字节、11 段。最近窗口 262,796 字节。构建结束后以五个独立进程分别测量，从打开磁盘 Store 到恢复完成的中位耗时 1.64 ms，范围 1.24–3.12 ms，进程最大 RSS 3,194,880 字节。并发构建期间另测五次，最长 28.40 ms。以上结果包含本机文件系统缓存影响。复现命令见 [README](../README.md#context-and-forks)。

宿主传入 ThreadOptions.context_window 后启用自动触发。已验证低收益保护、压缩后硬预算、输入溢出后单次强制压缩和分块中断恢复。重新发现会检查同一文件系统下最多 128 个保留文件路径。摘要默认跟随当前模型，也可通过 compaction.model 或 ThreadOptions.compaction_model 独立指定。原生分叉按当前窗口复制图片、直接与嵌套 Shell 日志、execute 长输出、独立的脚本 Store 与显式模型偏好。已用 DeepSeek 验证移走父目录后重载子会话并读回脚本数据。超过 8 MiB 的分叉按完整记录分段，最终一次发布。已覆盖分段与最终确认丢失、前段损坏和重启恢复。新版本不迁移旧版运行中的 execution 快照。

[摘要调度](../src/thread/schedule.zig) 按摘要目标重新投影并按完整步骤分块。服务报告超限时缩小当前块，保留此前候选。已验证对话模型切换、来源变更拒绝恢复、缩小首块后重启、独立预算和用量归属。CLI 离线测试使用独立的 Responses 与 Messages 服务，DeepSeek 实测通过同一模型的两个 Provider 绑定完成压缩和跨轮回忆。

Phase 6 通过 ThreadOptions.code_mode 或 external_tools 启用 execute。Native 和 WASI 共用 QuickJS-ng。普通工具和脚本子调用共用前后钩子、参数检查与路径发现。外部工具仅在脚本目录中可见。并发槽上限为 8。执行日志按父 CallId 追加，State 发布已确认偏移。成功脚本的键值快照以不可变 JSON Blob 保存，与父结果一起发布。OpenRouter 上的 DeepSeek 两轮实测完成外部查询、写入、读取和删除。

同一次 execute 在子调用之间复用 QuickJS-ng 实例。重启或 VM 丢弃后从已确认前缀重建。replaceExternalTools 原子替换宿主的完整就绪目录，当前脚本与重放使用启动时的发现快照。新派发和中断恢复重新核对当前工具契约。命名空间未变时不追加重复系统声明。旧版运行中脚本缺少目录快照，无法恢复。

[脚本输出](../src/codemode/output.zig) 已支持图片句柄、内联图片块和 Base64 数据 URL。超长文本保留首尾，完整文本和内联图片随提交交付。原生宿主将附件保存到 outputs/ 和 images/，核实新状态后才尝试删除上一份 Store Blob。用户可用 shellLogRetentionDays 指定新输出期限，空闲时用 /gc 回收已压缩且不再引用的过期输出。已接入嵌套 Shell 日志的独立到期时间与分叉复制。状态替换后崩溃，可在恢复时核对并回收旧脚本 Store 和执行日志。已实现首次发布前的独立临时目录、当前工作区遗留目录回收、未发布脚本快照与日志清理，以及内存与原生宿主间的分块附件复制。无法确认归属的文件保留。详见 [Code Mode 宿主说明](../README.md#code-mode)。

Phase 7 首批验收已接入 macOS 和 Linux 的 octoii 可执行文件。交互和 -p 共用 [NativeDriver](../src/native/driver.zig)，支持 JSONL、管道输入、按工作目录继续最近 Thread、精确恢复、分叉、压缩、模型切换及配置重载。默认关闭 Shell。凭据支持绑定端点的用户级 API Key 和可信预设环境变量。DeepSeek V4.1 Flash 1214 已通过真实 CLI 验证文件读取、编辑、回读、跨进程继续，以及通过 Code Mode 调用本地 MCP 工具并交付结构化结果。

[MCP Client](../src/mcp.zig) 支持用户级和显式启用的项目级 stdio 和 HTTP 工具服务、分页发现、HTTP 会话标识和 JSON 或 SSE 响应。并发启动共享两秒等待窗口，慢服务后台继续连接，单次建连超时 30 秒。stdio 和 HTTP 在调用中与终端空闲时都能接收工具列表变更，后台分页完成后一次发布。会话式 HTTP 服务声明 tools.listChanged 时使用独立 SSE 流，重连时携带已确认的事件 ID。会话式传输响应 ping。2026-07-28 服务使用 subscriptions/listen，按订阅 ID 和确认的过滤条件处理通知。/reload 在同一会话内复用配置未改变的服务，候选配置无效时保留原连接。断线或取消后撤下失效工具，下一轮任务或 /mcp reconnect 只重连不可用的服务，不重发结果未知的调用。/mcp enable 和 disable 仅影响当前会话。已验证按调用身份投递数值进度与发送取消通知。DeepSeek 实测在终端空闲期间发现新增工具，重载后沿用原进程，通过 Code Mode 成功调用。

[MCP 工作区和日志](../src/mcp/host.zig) 按服务显式开启。已接入会话式 roots/list、logging/setLevel、无状态目录与表单混合续传、请求级日志筛选。CLI 仅显示统计信息，SDK 可注册有界结构化日志回调。DeepSeek 配合本地模拟服务已验证目录应答、表单交互、日志统计及历史隔离。

项目服务通过 --project-mcp 按本次启动时读取的 .octoii/mcp.json 启用，同名声明整项替换。已验证默认忽略、子目录启动、用户配置重载、项目变更保留旧会话和合并上限。[脚本目录](../src/codemode/catalog.zig) 在恢复时核对外部工具来源，避免将旧调用派发给变更后的同名服务。DeepSeek 实测通过项目级 MCP 完成多轮交互。

[资源工具](../src/mcp/resources.zig) 通过 tools.mcp.* 按服务路由列表、模板和读取。已在两种传输上验证透明游标和二进制内容，DeepSeek 实测通过分页发现与读取。工具返回的单张图片可经 image(handle) 交付。暂不支持工具返回混合图片内容。

[MCP 交互](../src/mcp/elicitation.zig) 支持受限平面表单和 HTTPS URL。原生终端在前台复核并提交，非交互模式遇到需要用户回答的问题时报告 input_required。敏感字段识别采用启发式规则。

[无状态协议](../src/mcp/modern.zig) 已接入 server/discover、逐请求元数据和 [HTTP 路由头](../src/mcp/headers.zig)。服务明确返回 input_required 时，tools/call 和 resources/read 沿用原工具调用身份，每轮使用新 RPC ID，只携带最近一轮的回答和 requestState。单次调用最多续传八轮、共八个问题，共享 30 秒时限。[离线测试](../probes/stateless_mcp.py) 覆盖两种传输、订阅确认、多个问题、状态续传、URL 拒绝、非交互失败、断流和循环上限。DeepSeek 配合本地模拟服务通过多轮表单实测，Thread 只记录最终工具结果。

[终端编辑器](../src/host/terminal.zig) 支持 UTF-8 编辑、历史、命令补全、粘贴隔离与草稿保留。模型请求、重试等待和工具执行期间可追加指导或取消，独立压缩中可受理下一轮任务。仅前台驱动推进 Thread，持久化确认后才反馈受理。工具仍按队列串行执行。DeepSeek 实测已验证运行中追加指导和取消请求。离线伪终端覆盖压缩、重试、Shell、Code Mode 子调用、MCP 取消及恢复。支持工具名称、状态、耗时、精简编辑预览和 execute 子调用聚合，Ctrl+O 可展开最近四次结果。

模型选择通过 [Thread.step](../src/thread.zig) 提交，State.config 只保存 revision 和显式模型引用。/model default 恢复继承，-m 临时覆盖。运行中切换要求模型的工具能力一致。恢复按原模型和来源验证在途请求，后续逻辑请求采用新选择。已验证首次提交只写配置、确认丢失、退避中切换、进程中断恢复、清除偏好和压缩后的配置保留。

/login 与 /logout 支持按 Provider 管理 HTTPS 端点绑定的 API Key，隐藏输入，共享跨进程写锁，原子替换权限为 0600 的用户凭据文件。上表勾选仅表示首要场景通过。

[OAuth 登录](../src/host/login.zig) 支持预注册的公共客户端、授权码、PKCE S256 和本机回调。Provider 与 HTTP MCP 分开存储凭据。默认仅在请求前按需刷新，用户级 oauthBackgroundRefresh 开启后，[刷新任务](../src/native/auth.zig) 也在终端空闲时按有效期提前轮换，跨进程持锁复读。已用临时 HTTPS 服务验证双进程空闲刷新、轮换后请求、MCP 重连与退出登录。显式 MCP 登录会先发送匿名 server/discover，解析 401 Bearer 挑战中的 resource_metadata 和 scope。已用隔离 HTTPS 服务验证挑战头发现、请求头隔离及令牌轮换。暂不支持动态注册和 403 增量授权。

[配置校验](../probes/schemas.py) 对照用户与项目的 config.json 和 mcp.json 四份 Schema。--check-config 离线检查配置、合并约束和模型选择，不读取凭据或建立连接。原生安装将 Schema 放在 share/octoii/，CI 校验实际安装文件与 README 示例。

## 目标架构与实施差距

**基线为 `0d31a773`。** 下方 0–3 的勾选项和验收数字记录该提交及此前实现。旧版实现已归档至 `archive/agent-runtime-v1`。以下条目按新版验收标准独立记录。新旧存储格式不混读，不提供兼容层。

| 工作 | 规范 | 最小验收 |
|---|---|---|
| [x] 基础身份与消息 | [0001](rfcs/0001-thread.md)、[0002](rfcs/0002-model.md) | [共享分配器与 UUIDv7](../src/ids.zig)、[四种角色与内容块](../src/message.zig)、[独立调用方](../probes/kernel.zig)。原生 Debug、ReleaseSafe 和 WASI 均通过往返与分配失败测试 |
| [ ] 身份与持久记录 | [0004](rfcs/0004-storage.md#entry) | 持久化 nextId、可选 RequestId、四类 Entry 的 id、timestamp、type，验证嵌套 Message、显式 turn 归属、跨段去重与分叉引用 |
| [ ] 追加指导的持久化 | [0001](rfcs/0001-thread.md#追加指导steering)、[0004](rfcs/0004-storage.md#追加指导的持久化) | 受理时提交 execution.steering，注入时原子移入段。验证跨阶段去重、确认丢失、压缩期间追加、失败与取消收尾、恢复和分叉后的消息顺序 |
| [ ] 最小 State 与轮次终态 | [0004](rfcs/0004-storage.md#state) | 验证十字段 State、State.config 显式偏好与版本、独立的提交版本、每轮唯一 turn_end、未处理指导跨段查询与分叉隔离 |
| [ ] 按大小分段的 History | [0004](rfcs/0004-storage.md#物理分段) | history/ 每行一条 Entry，按 8 MiB 目标整批换段，state.json 为唯一发布点。验证跨段窗口、超大单批、两类日志尾部与确认丢失 |
| [ ] 摘要与系统基线 | [0004](rfcs/0004-storage.md#窗口定位)、[0002](rfcs/0002-model.md#systemmessage) | State.compaction 定位摘要，from 定位连续后缀。压缩不复制消息，首次对话请求建立完整基线，验证旧差量过滤、跨段重试和分叉位置重建 |
| [ ] 工具中断恢复 | [0004](rfcs/0004-storage.md#哪些操作可以继续)、[0003](rfcs/0003-tools.md#重放协议) | 移除通用外部副作用核实流程，保留 Store 提交核实。验证双重 safe、interrupted、第五次连续中断停止、取消收尾和脚本拒绝重放 |
| [ ] 用最新 Execution 恢复 | [0001](rfcs/0001-thread.md)、[0003](rfcs/0003-tools.md) | model 与 tools 两个分支，逆序结果、重试、取消及嵌套脚本恢复不重复副作用 |
| [ ] 同步上下文压缩 | [0005](rfcs/0005-context.md#预算与触发)、[0006](rfcs/0006-host.md#配置) | 用 reserveTokens 和 keepRecentTokens 替换百分比与轮数配置。验证单一切点、连续后缀、长轮次起始任务进入摘要、未获回复的输入、小窗口与 SDK 输出预算，不启动后台摘要 |
| [x] 独立压缩与任务受理 | [0001](rfcs/0001-thread.md#独立压缩期间的输入)、[0004](rfcs/0004-storage.md#独立压缩的恢复)、[0005](rfcs/0005-context.md#压缩调度) | 验证手动请求合并、压缩优先于指导注入、首条输入启动 Turn、独立取消、摘要发布和崩溃后继续用户任务且不重发独立摘要 |
| [x] Markdown 压缩摘要 | [0005](rfcs/0005-context.md#生成与发布摘要)、[0004](rfcs/0004-storage.md#压缩与分叉) | 用文本替换固定字段解析和逐条来源校验。验证无标题文本、分块失败、增量替换、JSONL 往返及恢复后单次投影 |
| [ ] 统一上下文投影 | [0005](rfcs/0005-context.md) | Native、Zig、C 和 Wasm 按相同的 cutoff 重建 SystemMessage、配对工具调用与结果，验证请求裁剪不会改写历史或分叉继承的消息 |
| [ ] 统一模型定义与 HTTP 传输 | [0002](rfcs/0002-model.md)、[0006](rfcs/0006-host.md) | 模型由配置或宿主提供，支持逐模型协议覆盖，验证默认 HTTP、外部注册、端点变化和原样重试 |
| [ ] 统一 Usage 与 Cost | [0002](rfcs/0002-model.md#usage-与-cost)、[0004](rfcs/0004-storage.md) | 验证缓存拆分、推理去重、实报优先、缺价和零费用、usage Entry 与助手消息互斥、重试及手动压缩计量、换段恢复与分叉清零 |
| [ ] 统一模型重试 | [0002](rfcs/0002-model.md#modelerror-与-retrypolicy)、[0004](rfcs/0004-storage.md) | 验证默认退避和 SDK 覆盖、限流与配额分类、断流、退避重启、取消后迟到唤醒、溢出恢复不重置预算 |
| [ ] 实现 ModelOptions | [0002](rfcs/0002-model.md#modeloptions)、[0005](rfcs/0005-context.md#预算与触发) | 验证推理等级和 off、可选模型输出容量、SDK 单次上限、按剩余空间计算实际输出及原样重试 |
| [ ] 原生 Anthropic Messages | [0002](rfcs/0002-model.md#anthropic-messages-适配器)、[0006](rfcs/0006-host.md#provider-预设与模型来源) | 验证 API Key 与版本头、system 和图文内容、工具配对、流式与非流式终态、缓存用量、max_tokens 预算及中断重试 |
| [ ] 主流 Provider 预设 | [0006](rfcs/0006-host.md) | 逐项核验端点、认证、流式响应和工具调用往返。验证离线加载及自定义连接，不内置模型列表或自动联网刷新 |
| [ ] 宿主管理 Provider 认证 | [0006](rfcs/0006-host.md#provider-认证与凭据) | 验证默认 auth.json 与替换存储、来源优先级、端点绑定、OAuth 并发刷新、退出与敏感信息隔离 |
| [ ] ExecutionEnv 与 FileSystem | [0003](rfcs/0003-tools.md#文件系统与目录) | 共享六个内置工具实现，验证 openFile、openDir、可选 write、stat、realpath、可选 Shell 与跨 Thread 修改协调 |
| [ ] 执行环境生命周期 | [0004](rfcs/0004-storage.md#执行环境绑定)、[0006](rfcs/0006-host.md#替换执行环境) | 验证共享实现、独立目录、空闲替换、失败回滚、分叉与恢复。共享文件系统不能代替 Shell 目标验证 |
| [ ] 目标路径规则 | [0003](rfcs/0003-tools.md#文件系统与目录) | 覆盖 POSIX 和 Windows 跨平台路径、home 展开、符号链接、大小写别名及新建文件协调 |
| [ ] FileReader 与 DirReader | [0003](rfcs/0003-tools.md#reader-契约)、[0006](rfcs/0006-host.md#executionenv-驱动) | 验证分块短读、文件替换、符号链接、目录项借用和跨页排序。模拟异步取消、错误与提前退出，核对资源释放和 Thread 往返次数 |
| [ ] 指令与技能发现 | [0005](rfcs/0005-context.md#发现协议)、[0006](rfcs/0006-host.md#executionenv-驱动) | 通过 discover 和 discovered 验证初始加载、最终路径检查、重启、压缩后重新发现、过期回执和原子重载 |
| [ ] 组装系统提示词 | [0003](rfcs/0003-tools.md#tooldefinition)、[0005](rfcs/0005-context.md#系统提示词) | 验证工具建议顺序、去重、禁用与热更新、脚本工具隔离、区块差量及重试一致性 |
| [ ] 统一 Shell 调用 | [0003](rfcs/0003-tools.md#shell-执行与输出)、[0006](rfcs/0006-host.md#原生-shell) | 直接与脚本入口共用 command、cwd 和可选 timeout。验证 SDK 的 argv、环境继承、解释器选择、默认无超时、毫秒时限、取消、回收与中断不重跑 |
| [ ] Shell 输出捕获 | [0003](rfcs/0003-tools.md#输出捕获) | 验证本地与远端就地落盘、尾部预览、进度阻塞、日志失败、管道排空和同一环境内的路径回读 |
| [ ] 统一读取和搜索分页 | [0003](rfcs/0003-tools.md#无状态分页) | 验证双重上限、超长单行、UTF-8 片段、稳定排序、nextOffset 推进与末页省略 |
| [ ] 简化文件读写与批量 edit | [0003](rfcs/0003-tools.md#单文件批量编辑) | 移除文件版本及写入条件。验证 write 创建与覆盖、edit 无需预读、同文件串行、唯一匹配、拒绝重叠、保留 BOM 和局部换行、严格空白匹配与失败诊断 |
| [ ] Code Mode 确定性重放 | [0003](rfcs/0003-tools.md#重放协议)、[0004](rfcs/0004-storage.md) | 在脚本启动、子调用派发、结果交付、处理确认和父结果提交处注入中断，验证逆序交付、调用数核对、Store 原子性及副作用去重。验证 executions/ 增量追加和终态后回收，测量并发读取的提交次数和磁盘增量 |
| [ ] 简化 Code Mode 执行 | [0003](rfcs/0003-tools.md#执行与让出) | 移除脚本定时唤醒、微任务游标和固定任务数上限，验证计算预算、取消、并发排队、工具边界重放和资源释放 |
| [ ] Code Mode Store | [0003](rfcs/0003-tools.md#code-mode-store)、[0004](rfcs/0004-storage.md#code-mode-store) | 验证不可变 JSON Blob 按变更写入，空值与删除、失败丢弃、分叉独立及旧引用回收 |
| [ ] Code Mode 输出 | [0003](rfcs/0003-tools.md#脚本输出) | 验证显式多图文顺序、模型可见日志、失败保留部分输出、文本首尾预览、外置及重放去重 |
| [ ] MCP 连接生命周期 | [0006](rfcs/0006-host.md#mcp-连接生命周期) | 验证首轮共享宽限期、仅发布就绪目录、断线撤回、按需重连、共享隔离及 /mcp 管理 |
| [ ] MCP 资源与交互 | [0003](rfcs/0003-tools.md#mcp-资源工具)、[0006](rfcs/0006-host.md#mcp-交互) | 验证 tools.mcp.* 路由、模板分页、Form 和 URL 回调、共享连接隔离、取消、非交互失败和敏感信息隔离 |
| [ ] 官方 MCP Client 与原生 CLI | [0006](rfcs/0006-host.md#mcp-客户端与配置)、[0003](rfcs/0003-tools.md#注册与发现) | 验证独立 mcp.json、两种传输、OAuth、动态目录、Code Mode 调用、进度、取消、断线和资源释放 |
| [ ] Code Mode 目录注入 | [0003](rfcs/0003-tools.md#目录注入)、[0005](rfcs/0005-context.md#系统提示词) | 验证结果类型生成、命名空间稳定排序、超限提示、区块差量与执行快照隔离 |
| [ ] Code Mode 工具发现 | [0003](rfcs/0003-tools.md#工具发现) | 仅提供同步 search()，验证完整名称优先、命名空间过滤、路径与签名、分页及冻结目录重放 |
| [ ] Code Mode 工具命名空间 | [0003](rfcs/0003-tools.md#javascript-工具命名空间) | 验证内置入口、外部两层访问、特殊字符、重名拒绝、签名与重放使用同一绑定 |
| [ ] 统一工具定义 | [0003](rfcs/0003-tools.md#tooldefinition) | 验证七字段 ToolDefinition、来源决定的入口、executionMode 与 replay 独立生效、统一输出预算 |
| [ ] 统一 Schema | [0003](rfcs/0003-tools.md#schema-契约) | 仅保留 schema.of 和 schema.typescript。验证内置 Zig 解码与声明一致、外部最终参数原样交付、本地引用有界渲染、复杂类型回退和无效输出不重跑 |
| [ ] 工具钩子 | [0003](rfcs/0003-tools.md#hooks)、[0004](rfcs/0004-storage.md#提交边界)、[0006](rfcs/0006-host.md#工具钩子) | 两个全局钩子默认关闭。验证业务校验前一次改参、最终路径指令检查、真实结果先提交、补丁契约、显式 null、脚本交付与中断重放 |
| [ ] 统一工具结果 | [0003](rfcs/0003-tools.md) | 统一终态 status 和前置钩子 action，校验嵌套调用返回值、诊断隔离及重放 |
| [ ] 分离工具进度与最终结果 | [0003](rfcs/0003-tools.md)、[0006](rfcs/0006-host.md) | 全量、合并或省略进度不改变最终结果，验证迟到进度、背压与恢复 |
| [ ] 精简历史访问 | [0003](rfcs/0003-tools.md)、[0004](rfcs/0004-storage.md) | 复用普通文件工具，去掉专用历史协议、BM25、稀疏索引与历史占位映射 |
| [ ] 统一 step 输入输出 | [0001](rfcs/0001-thread.md#input-与-output)、[0006](rfcs/0006-host.md#输出消费与订阅) | 15 种语义输入（原生取消分为两个标签）和有序 Output 数组，18 种 Event、8 种 Effect。验证整次交付、交错顺序、异步回送、订阅和跨宿主一致性 |
| [ ] 统一 prompt 回执 | [0001](rfcs/0001-thread.md#prompt-回执)、[0006](rfcs/0006-host.md#输出消费与订阅) | 用 input_accepted、input_rejected 交付 Receipt 或 InputError。验证立即与异步拒绝、Busy、重复键和确认丢失，不重复启动或注入 |
| [ ] 复测已知差异 | [0006](rfcs/0006-host.md) | 撤销串行或脚本钩子后继续推进，恢复时按当前宿主裁减能力，嵌入端遵守预算，工具轮次无用量遗漏 |

### 待讨论

- 单条 Entry 超出 read 的行限制或正文外置时，如何让普通文件工具读取完整历史文本。
- 补齐每种 Input、Output 的独立协议向量及完整跨宿主故障矩阵。
- Shell 和 Code Mode 输出的过期处置元数据如何编码。
- 复核嵌入接口的大窗口资源上限，以及浏览器宿主与低内存环境下的恢复代价。

---

以下为以往实施记录。

## 0 · 工程基线

- [x] 用 Git 标签 `archive/terminal-runtime-v1` 保留旧实现和旧规范。
- [x] 建立 Zig 0.17.1 静态库、CLI、工具名称测试及 Debug / ReleaseSafe 验证流程。
- [x] CLI 支持帮助和版本查询，未实现的任务返回非零退出码。
- [x] 用 test-bins 导出独立测试程序。在 [ARM64 Linux](LINUX.md) 上运行 Debug、ReleaseSafe、CLI 和跨宿主验收，验证快速分叉后的最新 Thread 选择。

## 1 · 最小执行路径

- [x] 实现 [Thread](rfcs/0001-thread.md) 与内存宿主。以固定时间和模型事件验证确定性操作序列。当前路径不使用随机数。
- [x] 根据 [模型协议](rfcs/0002-model.md) 串起读取、条件编辑、重新读取及最终答复。测试断流、取消和迟到结果。此阶段只处理固定响应与串行工具调用。
- [x] 在 macOS arm64 和 wasm32-wasi 原型上验证 [QuickJS-ng](rfcs/0003-tools.md) 的异步调用、中断和重放。记录产物大小、启动耗时和峰值内存。

### QuickJS-ng 可行性记录

用 Zig 0.17.1、QuickJS-ng 0.18.0 和 Node 26.15.1 执行 `zig build probe -Dquickjs-probe=true`。两个目标采用 ReleaseSafe 并剥离调试符号。以下为本机七轮独立执行的中位数，仅作基线。

| 目标 | 独立探针产物（字节） | 首次初始化 | 重放并完成 | QuickJS 分配器峰值（字节） |
|---|---:|---:|---:|---:|
| macOS arm64 | 1,485,584 | 0.225 ms | 0.292 ms | 201,856 |
| wasm32-wasi | 1,295,919 | 4.887 ms | 1.521 ms | 164,388 |

初始化只计创建 Runtime 和 Context。重放计时包括新建引擎、重跑脚本、恢复已交付的 B、首次交付 A、检查结果与释放。两者均不含进程启动和 Wasm 编译、实例化。分配器峰值按两次脚本运行中同时存活的可用分配字节统计，不含独立的内存限额对照、宿主、栈和 Wasm 线性内存预留。各运行时释放后均为零。

[固定脚本](../probes/quickjs.zig) 验证 Promise.race 先返回 B，Promise.all 仍按 A、B 排列。中断回调停止无限循环。8 MiB 的 ArrayBuffer 在 4 MiB 限制下失败，在 16 MiB 限制下成功。探针只测量引擎，Thread 集成另由第二阶段的测试覆盖。WASI 宿主无需 JSPI；第二阶段另行验证逻辑时间、固定随机种子和持久化故障恢复。[Chrome 宿主](../probes/browser.html) 验证固定时钟、内存增长、跨实例恢复和脚本编辑。

## 2 · 可恢复的工具执行

- [x] 内存宿主支持 read、write 和 edit。接入 before_tool_call，覆盖跳过、钩子执行期间停用、取消、版本冲突及迟到结果。
- [x] read 按内容识别 PNG、JPEG、GIF、WebP、BMP，方向正常的小图透传，超限图片按比例缩放。JPEG、PNG、WebP 支持 EXIF 八种方向校正，转换后输出 PNG，保留原文件及版本。验证纯文本模型降级和工作区覆盖后的附件生命周期。
- [x] 内存宿主支持按行分页读取、grep 和 glob。验证递归路径、正则子集、长行预览、稳定分页与资源上限。
- [x] 加入默认关闭的 macOS/Linux Shell 宿主，覆盖取消、退出码、流式日志、尾部预览和管道读取超时。验证真实模型按路径检索截断内容，命令只执行一次。
- [x] 接入进程组取消、进程级超时和宿主隔离启动器。覆盖管道提前关闭、子进程取消和隔离启动失败。
- [x] 将 QuickJS-ng 接入 execute，支持按名称注册外部工具、串行子调用、子调用钩子和有序重放。宿主动作支持结果钩子，恢复时不重复执行已记录动作。
- [x] QuickJS-ng 按微任务批次让出，支持计时事件去重、取消和写入完成后的恢复。验证引擎底层分配失败时释放资源。
- [x] Native 和 Node WASI 运行同一套库测试。WASI 跳过依赖原生进程和目录的用例。
- [x] 支持带版本的外部工具、受限 JSON Schema 校验、改参后重新执行钩子、脚本图片交付及 QuickJS 资源限制。验证并行逆序完成后重启只重试未完成的读取。
- [x] 内存与磁盘 `load` / `commit`、JSONL 权威批次日志（`journal/000001.jsonl` 按起始 Seq 命名）、可选可重建 `checkpoint.json` 缓存、Blob 去重与回收。删除旧版 CBOR 与兼容路径。验证未提交只读重放、副作用先提交后派发、提交前失败、确认丢失、旧写者失效、钩子及结果处理恢复。
- [x] 实现 [原生存储](rfcs/0004-storage.md) 的 JSONL 权威日志、可重建 JSON 检查点、原子发布与 Blob 回收。验证中断、回执丢失和旧输入去重。
- [x] 实现上下文预算、完整批次切分、低收益保护、五字段摘要校验、内存工作区指令发现和技能索引。
- [x] 通过模型回调接入 [摘要生成与发布](rfcs/0005-context.md)，验证压缩期间追加输入、模型切换、取消及恢复。支持 BM25 历史检索、真实目录指令发现和技能按需加载。
- [x] Zig 宿主可通过 [异步存储接口](STORAGE-AUDIT.md) 处理 load 和 commit，核对回执、候选摘要和提交位置。原生日志独立记录配置、压缩边界与 Turn 终态。
- [x] 原生窗口恢复校验检查点内容和日志前缀，分叉将父来源与本地引用分离。用 `zig build test-scale -Doptimize=ReleaseSafe` 验证十万事件后的启动读取量。
- [x] 窗口恢复只保留固定消息和未压缩的后缀，普通脚本和窗口内读取无需重放旧历史。
- [x] 历史搜索和窗口外读取逐轮释放消息，保留匹配片段与评分数据，按需加载图片。
- [x] 原生宿主在轮次提交后维护稀疏索引，随检查点保存。重启后已覆盖的单条读取只校验目标区间。未覆盖的读取和全文搜索仍可能扫描全部日志。

## 3 · 宿主与交付

- [x] Zig 应用层提供 Thread 回执、统一观察回调、模型与工具交付，底层继续支持异步 step 驱动。

- [x] 接入 Responses 和 Chat Completions HTTP 完整响应，提供外部 Provider 事件入口。通过本地 HTTP 服务验证脚本调用、工具回传和截断响应。
- [x] 接入分层 JSON 配置、原生工作区、非交互 `-p` 与 JSONL 终态。
- [x] CLI 支持工作区隔离的磁盘恢复、直接执行文件操作与版本检查。以独立进程和伪终端验证恢复、冲突、外部路径、模型切换与配置重载。
- [x] 支持运行中切换模型。验证切换前后重启、原请求重试、摘要失效和三种宿主的同源字段隔离。
- [x] 接入自动压缩、空闲时 `/compact` 和输入溢出后的一次压缩重试。使用独立摘要模型验证工具隔离、原子发布和窗口恢复。采用最近有效的接口用量加新增消息估算；模型、指令、工具声明或摘要窗口变化后重新估算。
- [x] 支持 Responses 与 Chat Completions 的 SSE 解码和 JSONL 进度。按位置组装工具参数，保留调用来源，按内部 ID 配对。验证逐字节输入、截断和快照冲突。
- [x] 交互终端支持 UTF-8 行编辑、历史和命令补全、粘贴隔离、调整窗口宽度、工具摘要和详情。通过伪终端验证请求期间追加指导、Esc 与 Ctrl+C 取消以及重启后不重复派发。
- [x] 保留响应分块、推理摘要和同源续传字段，隔离不同模型与摘要请求。按尝试保存用量和失败原因，限制每轮重试次数与总等待时间。验证重启延续、过期回执、取消和限流。
- [x] `/login` 支持在交互终端隐藏输入、取消与恢复终端状态，按 HTTPS 端点将凭据原子写入用户目录。
- [x] `/fork` 从已提交的轮次末尾分叉，只继承最新已提交的摘要、固定消息和未覆盖原文。独立复制窗口所需的附件与日志，保留消息编号和出处，隔离回执。
- [x] 提供纯 JSON 的 [C ABI v2 和 WASI 模块](EMBEDDING.md)（20 个公开 C 函数，独立二进制 Blob 边界，增量 `load`/`commit` 与可选 `checkpoint.json`），以相同的异步虚拟工作区驱动直接与脚本编辑，验证钩子、冲突和中断恢复。
- [x] 按 [宿主规范](rfcs/0006-host.md) 验证 C 和 Wasm 的所有权、取消、释放、分配失败和错误返回。冻结 [ABI v2](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/include/octoii.h)，独立管理协议与日志版本。
- [x] [三种宿主的共同验收](EMBEDDING.md) 覆盖直接与脚本编辑、钩子恢复、并发修改冲突、派发后取消及结果核实、延迟模型切换、作业切片与结果钩子。逐次比较事件和完整 Effect 批次，记录 Wasm 启动、线性内存与恢复耗时。
