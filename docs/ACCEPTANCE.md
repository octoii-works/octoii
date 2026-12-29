# Octoii 验收审计

## 第八轮背压与取消复验

本轮记录 `06af69f6` 之后新增的本地验收。[该提交的 CI](https://github.com/octoii-works/octoii/actions/runs/52503416560) 不包含以下工作区改动。

- [原生驱动](../src/native/driver.zig)在分片队列持续非空时也处理控制输入。CLI 实现可选的 Controls.poll，宿主每次最多交付一条命令。回调内直接重入同一驱动的 drive、configure 或 replaceEnv 返回 Busy。低层宿主仍需自行隔离 Thread 的生命周期。
- [并发验收](../probes/kernel.zig)用同步信号停住前台，填满 16 个分片槽。存储先完成写入，再报告确认丢失。前台独立核对提交位置后才发布受理结果，64 个文本分片及追加指导各交付一次。另一用例在最后一个文本增量才排入指导。取消和宿主提前退出会等待生产者结束。立即完成和队列阻塞两种情况下，恢复均拒绝旧模型尝试的迟到结果。
- [浏览器宿主](../probes/browser.html)覆盖 596 帧、31 个实例、12 次恢复。每次恢复后都等新实例重新发出同阶段、同 Ticket 的钩子，再交付已经完成的旧回调。12 个旧回复全部在宿主层丢弃。此项没有向 ABI 传入已经释放的句柄。
- [独立文件系统宿主](../probes/readers.zig)在两个不同 cwd 的 Thread 上并发执行短读和目录遍历，分别在中途和到达末尾时取消一方。被取消一方关闭后再完成另一方，检查读取次数、结果路径和每个句柄恰好关闭一次。取消技能元数据读取时，文件与外层目录也都关闭，未发布部分指令。
- macOS arm64 上 Debug 和 ReleaseSafe 各通过 232 项。WASI 通过 135 项，跳过 43 项。55 项原生宿主测试连续独立执行三次均通过。Zig、C 和 WASI 的 17 条轨迹一致，C 离线验收 62 项、CLI、81 项配置对照、OAuth 与 SDK 凭据测试通过。
- DeepSeek 的 native、responses、snapshot、completions 和 compact 首次通过。code 在第三次请求发生 TlsInitializationFailed，独立重跑后通过。未改变传输重试策略。

## 第七轮凭据来源与钩子复验

本轮记录 `558e81f5` 之后的本地验收。原始矩阵仍保留审计时的结论。

- [凭据选择](../src/host/config.zig)按运行时注入、宿主存储、预设环境变量的顺序解析。匿名配置跳过所有来源。覆盖无记录、读取失败、格式错误、空密钥、端点不匹配、自定义端点和退出登录后重新解析。
- [独立 SDK 宿主](../probes/credentials.zig)将待发送请求提交到磁盘，进程退出后先尝试更换端点，再恢复原目标。端点变化在读取凭据前即被拒绝。原目标返回 503 后再次查询宿主存储，第二次请求携带新值。401 不切换账号。测试刻意让默认 auth.json 无法解析，SDK 仍可恢复，文件保留原样。
- [本地 HTTPS 服务](../probes/oauth.py)核对 Responses 的 Bearer、Messages 的 x-api-key 与版本头、匿名请求无认证头。服务错误包含合成标记，测试检查请求正文、公开事件、持久化文件和进程输出均不含该标记。此处只覆盖合成错误和固定模型响应。
- [跨宿主测试](../probes/embed.mjs)增加直接调用和嵌套调用的结果替换、转换失败共四组场景。提交读取结果后重启，确认改参和 Ticket 延续，迟到的前置决定无效，工具不重复执行。Zig、C、Node WASI 共 17 条轨迹一致。Chrome 完成 596 帧、31 个实例、12 次恢复。[NativeDriver](../probes/kernel.zig)另测缺少钩子处理器后恢复，直接调用收到模型文本，脚本收到结构化值，转换失败不暴露原文。
- macOS arm64 的 Debug 与 ReleaseSafe 各通过 228 项，WASI 通过 134 项、跳过 40 项。系统 cc 构建的 C 消费程序通过 62 项，CLI 和 81 项 Schema 对照通过。DeepSeek 的 native、responses、snapshot、completions、code、compact 六组实测通过，均使用新的文件凭据解析路径。匿名、401、503 和 Messages 使用本地服务验证。
- 复现方式见 [SDK 凭据示例](../README.md#host-credential-sources) 和[嵌入验收](EMBEDDING.md#acceptance-scope)。命令沿用第六轮流程。

## 第六轮跨进程 OAuth 与浏览器复验

[第五轮 CI](https://github.com/octoii-works/octoii/actions/runs/52496815688) 已通过 Windows 嵌入验收，Ubuntu 上此前触发 BADF 的原生测试及 ReleaseSafe 构建也已通过。以下是 `afffa315` 之后新增的本地验收。

- [OAuth 进程探针](../probes/oauth.zig)使用公开的 CredentialStore 和 HTTPS 传输。[本地签发服务](../probes/oauth.py)为 Provider 与 MCP 分别验证发现、授权码交换和 PKCE，MCP 另核对匿名探测及 resource。授权回调参数由测试服务返回，不打开第三方登录页面。测试 CA 仅加入探针的 HTTP 客户端，凭据和证书均放在临时目录。
- 每种目标分别验证三个独立进程并发访问过期凭据，服务只收到一次刷新。刷新期间锁保持到场景允许服务回复。其他账户写入不会丢失，退出登录后重读仍无凭据。503 保留原文件，invalid_grant 清除失效的刷新凭据，等待进程不再次提交。覆盖按需刷新。后台刷新默认关闭，定时唤醒由原有单元测试覆盖。
- [Chrome 宿主](../probes/browser.html)在 macOS arm64 上加载 ABI 3、Wire 2、Storage 1 的 WASI 模块。[驱动](../probes/embed.mjs)先对比 Zig、C 与 Node WASI 的 13 条执行轨迹，再由独立的浏览器实例按 C 消费程序记录的输入驱动内核。424 帧均匹配，包含 23 个 Wasm 实例和 8 次跨实例恢复。内存增长后重新读取 60,000 字节附件，单实例线性内存峰值为 6,684,672 字节。该值不包括浏览器或 JS 堆。模型、文件工具及持久存储使用固定输入，未连接真实 Provider 或 IndexedDB。
- [CI 配置](../.github/workflows/ci.yml)在 Linux 和 macOS 运行跨进程验收，Linux 另运行无头 Chrome。两个系统独立报告失败。复现步骤见 [README](../README.md#build-and-verify) 和[浏览器宿主说明](EMBEDDING.md#browser-host)。

## 第五轮离线绑定与重连复验

本轮在 `b0888d5d` 之后验证以下行为。原始矩阵保留审计时的结论。

- [恢复测试](../probes/kernel.zig)在前置钩子完成前后分别断开工具，连续恢复两次。原 Ticket 保持不变，已确认的改参不会丢失或重复请求。撤销、停用、来源变化和取消均不会派发等待中的调用。已发出但无法确认原绑定的调用按 interrupted 收尾。
- [CLI 测试](../probes/cli.py)让 stdio 服务在收到第一次调用后退出。首次等待和再次离线恢复都返回退出码 3 和相同的 ThreadId、turnId。恢复连接后服务只收到第二次调用。伪终端分别验证 /cancel、/mcp disable 和 /mcp reconnect。
- [共享客户端](../src/mcp/shared.zig)由同一非交互宿主显式创建。[并发测试](../src/mcp.zig)用两个 Thread、相同的调用 Ticket 和一个真实 stdio 测试进程。初次连接和模拟掉线后各启动一个进程，两份目录都完成撤下和恢复。共享客户端串行发送请求。进度和交互回调仍需独立客户端。
- macOS arm64 上 Debug 和 ReleaseSafe 各通过 226 项。WASI 通过 133 项，跳过 39 项。系统 cc 与 Zig 构建的两个 C 消费程序各通过 62 项，输出一致。Zig、C、WASI 的 13 条轨迹一致，包含等待期间完成钩子改参。[十万行历史恢复](../probes/history_window.py)仅载入 4 行共 514 字节，三个无效指针均被拒绝。原生 CLI、81 项配置对照和 DeepSeek 的 native、responses、snapshot、completions、code、compact 六组实测通过。
- [上一轮 CI](https://github.com/octoii-works/octoii/actions/runs/52493263696) 的 Windows 嵌入任务通过。Ubuntu 的 8 项测试在同步目录时触发 BADF，macOS 任务被取消。本轮[目录同步](../src/native/attachments.zig)使用可读取的目录句柄，保留 fsync 并增加回归测试。Linux musl 测试程序和 Windows GNU 嵌入产物已交叉编译，当前改动仍待目标系统复验。

## 第四轮工具停用与原生流复验

本轮在 `bcd5e866` 之后验证以下行为。原始矩阵继续保留基线判定。

- [原生钩子](../probes/kernel.zig#L2097)验证等待写入时通过 Controls 更新停用列表，前置处理器收到取消，未写入目标文件。[离线探针](../probes/acceptance.py)覆盖直接调用、脚本子调用、外部工具、execute、写前发现、并行读取、恢复、重新启用和后置转换。配置已发布但确认未收到时重启，不再派发旧调用。原请求重试保留原声明，执行前按当前目录重新核对。
- [原生流测试](../probes/kernel.zig#L2010)要求观察者在 Provider 返回前接收首段文本。连续输入超过队列容量时保持顺序，结束快照只补齐后缀，冲突时不提交助手消息。[协议测试](../src/model/tests.zig)将 Responses、Completions 与 Messages 的分片送入内核组装器核对。[CLI 回归](../probes/cli.py#L397)验证 JSONL 进度、唯一终态、截断和不公开的推理内容。
- macOS arm64 的 Debug 和 ReleaseSafe 各通过 223 项。WASI 通过 132 项，跳过 39 项。系统 cc 与 Zig 构建的 C 消费程序均通过 59 项离线验收，输出逐字节一致。Zig、C 和 WASI 的 12 条轨迹一致。CLI、MCP 离线回归、81 项配置对照和十万行历史窗口检查通过。
- OpenRouter 上 DeepSeek V4.1 Flash 1214 的 native、responses、snapshot、completions、code 和 compact 六组实测均通过。新增 native 场景经过两次请求、一次工具调用和一次公开文本更新。Messages 使用本地协议样例。
- **平台边界**。Linux x86_64 musl 的内核与消费程序测试二进制、Windows x86_64 GNU 的嵌入库和两种消费程序均在 macOS 上交叉编译成功。[Windows 路径测试](../probes/kernel.zig#L2080)在 macOS 和 WASI 上验证盘符、UNC 和主目录。尚未在 Linux 或 Windows 上执行本轮产物，Windows 嵌入验收已加入 [CI](../.github/workflows/ci.yml)。Windows 原生 CLI、Shell 和浏览器宿主不属于这次运行证据。

## 第三轮配置、模型流与历史复验

本轮在 `608d3213` 之后验证以下行为。原始矩阵仍保留基线判定，未对全部 259 项重新签署验收。

- [配置与恢复](../src/storage/tests.zig#L1327) 在同一次 configure 中设置推理强度和两项预算。非法补丁不改变状态。模拟确认丢失并重启后，在途请求沿用旧版本、推理强度和 777 个输出 Token 的上限，下一请求使用新偏好及宿主提供的 555 个 Token 上限。清除覆盖后恢复继承。CLI 测试验证了 /reasoning 的设置、重载和清除。
- [模型流](../src/thread/tests.zig#L644) 验证多块乱序、公开推理摘要、拒答、结束快照补齐和追加指导。工具参数在开始时取得内部 CallId，只有成功终态可以进入前置钩子。快照冲突、参数不完整、拒答与调用混合及截断均未派发。低层输入协议的复验不代表 NativeDriver 已把 HTTP 分片逐个转发给观察者。
- [历史查询](../src/storage/tests.zig#L1395) 使用三段历史，覆盖同一轮内分页、跨段查找、游标过期、未确认尾部和排除普通用户消息。[交互测试](../probes/cli.py#L988) 在取消后完成新一轮，检查未处理指导已经越过压缩切点，重载后仍可按原 ID 找回，未被注入新请求。
- macOS arm64 上 Debug 和 ReleaseSafe 各通过 220 项。WASI 通过 131 项，跳过 37 项。Zig、C、WASI 的 12 条轨迹一致，两种 C 构建均通过 49 项离线探针。CLI、MCP、81 项配置对照、十万行历史窗口与 DeepSeek 五组实测通过。
- **接口变化**见[嵌入指南](EMBEDDING.md#configuration-and-streaming)。调用方改用 configure。对话执行和摘要快照新增必填的 configRevision，缺少该字段的旧在途快照无法恢复。后续仍需验证运行中停用工具时的钩子撤销、原生流事件交付与更多平台。

## 第二轮宿主复验

本轮在 `f2163d8f` 之后补齐宿主行为。原始矩阵保留当时的判定，以下证据按场景记录。

| 场景 | 验证结果 |
|---|---|
| [直接调用](../probes/kernel.zig#L1718)与[脚本子调用](../probes/kernel.zig#L1943) | NativeDriver 在缺少处理器时保留待决请求，重启后前置改参、实际读取和后置转换各一次。转换报错时不交付原文。嵌套测试覆盖父子四次回调、一次外部派发、程序值与展示文本分别替换 |
| [切换环境](../probes/kernel.zig#L1782) | 切换期间拒绝新任务，发现失败、取消和迟到结果均不替换原环境。从可写切为只读再移除，下一次模型请求更新指令、工具和脚本目录。恢复后可重新启用，切换本身不提交历史或偏好 |
| [Shell 进度](../probes/kernel.zig#L1851) | 原生消费者阻塞时保留全部 240011 字节、末行和退出码 7。文件超限仍保留预览与退出状态，不返回路径。进度允许丢弃，宿主回调须配合取消。未覆盖第三方远端 Shell 的实现 |
| [可选全文保存失败](../probes/kernel.zig#L1889) | 真实磁盘保存失败后，带钩子和不带钩子两条路径均保留首尾、图片和一次 Store 更新。替换提交丢确认后通过核实恢复。文件引用已撤回，未再次运行脚本 |
| [嵌入协议](../probes/embed.mjs) | C 与 WASI 分别验证候选切换、撤销、旧 Ticket 和环境移除。11 条原生 Zig、C、WASI 轨迹核对阶段和父调用身份。两种 C 构建的 [43 项离线验收](../probes/acceptance.py) 输出一致 |

macOS arm64 上 Debug 和 ReleaseSafe 各通过 216 项，WASI 通过 129 项，跳过 35 项。已验证原生 CLI、MCP 离线服务、81 项配置对照、十万行历史窗口恢复，以及 DeepSeek 的 responses、snapshot、completions、code、compact 五组真实请求。C 和 WASI 的驱动命令见[嵌入指南](EMBEDDING.md#switching-environments)。完整验收仍需补齐通用配置事务、公共模型流事件、跨段历史查询和跨平台实机等证据。

## 首轮修复复验

原始[验收报告和证据链接](https://github.com/octoii-works/octoii/blob/50fa40861e66ff161828e618f010cd66a31a9f0c/docs/ACCEPTANCE.md)与[逐项矩阵](https://github.com/octoii-works/octoii/blob/50fa40861e66ff161828e618f010cd66a31a9f0c/docs/ACCEPTANCE-MATRIX.md)保留在审计提交中。以下复验覆盖本轮修复，尚未重新核验全部 259 项判据。

- [离线验收](../probes/acceptance.py) 原有 25 项全部通过，新增 17 项也通过。系统 cc 和 Zig 构建的 C 消费程序输出逐字节一致。CI 在原生宿主对照后运行这组探针。
- 取消等待中的钩子和路径发现会撤销原 Ticket。转换失败、取消及取消后才收到真实结果时，保留状态和用量，阻止未转换内容进入后续请求。覆盖并行、嵌套、重启及迟到回执。纯文本拒答正常结束，含调用的拒答无法触发钩子或工具。
- [摘要重试与恢复](../src/storage/tests.zig) 覆盖退避预算、提前和重复唤醒、丢确认、连续重启、原 ID 取消和等待期间受理输入。相关模型绑定变化使候选失效。已派发尝试缺少用量时记录不完整，计时器上预留的请求不计费。查询旧回执失败只拒绝该次输入。分页参数的可空性及上下限与解码行为一致。
- macOS arm64 上 Debug 和 ReleaseSafe 各通过 211 项。WASI 通过 128 项，跳过 31 项。Zig、C 和 WASI 的 11 条执行轨迹一致。CLI、MCP 离线用例、81 项配置对照与十万行历史窗口探针通过。OpenRouter 上 DeepSeek V4.1 Flash 1214 的 responses、snapshot、completions、code、compact 五组实测均通过。
- **升级边界**见[嵌入指南](EMBEDDING.md#durability)。进行中摘要的快照增加三个必填字段。旧版未完成的摘要快照不能直接恢复。完整验收仍待高级 SDK、环境替换、流式输出与跨平台等条款逐项复验。

## 原始审计基线

以下各节均记录原始审计时的行为。审计基线为 [b889bc7d](https://github.com/octoii-works/octoii/commit/b889bc7df6ffdcfa82d3f903f7c1482498139245)，分支 `refactor/kernel`。2026-12-29 在 macOS arm64、Zig 0.17.1、Node.js 26.15.1 上执行。审计只增加证据和文档，未修改运行时代码或已批准的 RFC。

**结论为暂不签署完整验收。** Phase 0 至 8 的主要路径可以运行。现有测试全部通过，但后置转换被取消时原始内容会进入下一次请求，外部模型回送互相矛盾的终态也能触发写入派发。建议先解决这两项，再冻结嵌入协议和发布版本。

## 覆盖范围

[逐项矩阵](ACCEPTANCE-MATRIX.md) 逐行链接判据、测试或实现及缺少的证据。计入 RFC-0000 的 3 个贯穿步骤、11 个跨模块场景和 RFC-0001 至 0006 的所有验收条目。保留跨文档重叠，不把正文示例、类型字段和历史路线图重复计数。正文约束另列在下文。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 5 | 6 | 3 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 6 | 11 | 2 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 9 | 20 | 0 | 1 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 21 | 44 | 5 | 14 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 11 | 28 | 2 | 2 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 9 | 17 | 3 | 2 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 9 | 21 | 4 | 4 | 38 |
| 全部 | 70 | 147 | 19 | 23 | 259 |

- **已验证**表示本次运行有直接断言或可组合的等价证据。
- **部分**表示只跑通子场景，或者尚缺指定组合、时序、计数或宿主对照。
- **偏差**表示复现了相反行为，或当前实现与条款有明确差异。
- **未验证**表示未执行对应条件。实现存在、编译通过和测试名称相近均不能代替场景验证。

行数不能当作项目完成百分比。相同问题可能命中多行，正文约束也可能没有对应的验收行。例如 0002 的表内没有单列无用量的中断尝试。下方 10 个未满足的探针断言与表中 19 个偏差场景有交集，不应相加。

## 需要优先处理的复现结果

[独立探针](../probes/acceptance.py) 只向真实 C 消费程序发送固定 JSON，使用合成内容及内存提交，不执行模型请求或文件工具。分别使用系统 cc 和 Zig 工具链构建 C 消费程序。两次输出逐字节一致，共 25 项断言，15 项通过，10 项发现差异。优先级是本次审计建议。

### 1. 先保护工具结果与动作边界

| 探针 | 实际观察 | 影响和关闭条件 |
|---|---|---|
| [cancel-after-hook](../probes/acceptance.py#L127) | read 返回合成文本 RAW_FIXTURE，after 钩子等待期间取消。下一次模型请求仍含原文 | [取消分支](../src/thread/dispatch.zig#L281) 直接复用 f.result。若宿主依赖转换限制交付，取消会绕过转换。按 [结果交付规则](rfcs/0003-tools.md#L510) 保留真实状态和用量，只将安全的诊断或已确认转换值交付。增加直接、并行、嵌套、恢复后再发起新请求四组断言 |
| [refusal-with-call](../probes/acceptance.py#L274) | 同一完成快照同时包含 refused=true 和 write，内核仍发出一次 write。对照组 incomplete 的派发次数为零。测试没有执行写入 | [HTTP 解码](../src/model/provider.zig#L435) 拒绝这种组合，[归一化入口](../src/thread.zig#L1440) 未做同等检查。外部 Provider 或嵌入者绕开 HTTP 时会出现差异。建议统一拒绝矛盾快照，确保零钩子、零工具派发，保留正常纯文本拒答 |
| [cancel-before-hook](../probes/acceptance.py#L112) | 取消等待前置钩子的串行 write，只返回 step_end、committed 和 turn_end，未返回匹配 Ticket 的 cancel。迟到回执确实被忽略 | [串行路径](../src/thread/dispatch.zig#L281) 与 [并行撤销](../src/thread/reads.zig#L53) 不一致。宿主可能仍保留等待交互。按 [取消规则](rfcs/0001-thread.md#L199) 在意图确认后撤销未决钩子和发现请求，并核对仅撤销一次 |

这里的原文指已经交给 Thread 的数据。后置转换无法清除此前合法保存的执行快照，也不能替代宿主在工具回送前的敏感信息过滤。

### 2. 修复压缩、计量和受理失败

| 探针 | 实际观察 | 关闭条件 |
|---|---|---|
| [stale-summary](../probes/acceptance.py#L192) | 以 32768 窗口启动手动摘要，切到 8192 的另一个会话模型，未指定独立摘要模型。旧结果仍追加 compaction 并更新指针 | [发布流程](../src/thread.zig#L714) 应按 [基线规则](rfcs/0005-context.md#L118) 重新判断相关变更。仅受理新输入时继续，相关绑定失效时丢弃候选并保留已受理任务。另测独立摘要模型不受无关变更影响 |
| [summary-backoff](../probes/acceptance.py#L189) | 独立摘要收到 network 错误后直接 committed、compaction_end，未产生 timer | [摘要分支](../src/thread.zig#L615) 只有分块和溢出缩小路径。区分同次模型请求的普通退避与重新启动整个手动压缩。补测原 ID 取消、退避间受理和重启不唤醒 |
| [unknown-retry-usage、restore-usage、cancel-usage](../probes/acceptance.py#L160) | 未报告用量时，网络失败进入重试、在途模型重启和取消三种路径均无相应 usage 行。前两者为空追加，取消只追加 turn_end | [重试](../src/thread.zig#L1424)、[恢复](../src/thread.zig#L386)、[终态](../src/thread.zig#L1507) 应按 [存储规则](rfcs/0004-storage.md#L153) 对已派发尝试记录空用量和正确状态，标记不完整。未派发的等待项不得多算，重投确认不得再计 |
| [lookup-failure](../probes/acceptance.py#L198) | 压缩后重投旧键得到 load.lookup。尝试回送失败时 ABI 返回 3，即无效输入。[Loaded](../src/storage.zig#L275) 无查询失败变体，[原生驱动](../src/native/driver.zig#L270) 直接上抛加载错误 | 为查询失败定义可表达的回执，解除等待并只发布一次 input_rejected(storage)。必须与查无记录区分，不能把查询失败解释为新任务。ABI 3 是本次调用的错误码，与 CLI waiting 退出码无关 |
| [nullable-schema](../probes/acceptance.py#L143) | read.limit 的 inputSchema 只声明 integer，但显式传 null 仍得到 tool 动作 | [生成器](../src/tools.zig#L325) 展开可选类型时丢失可空语义。分别核对是否必填、可空、默认值、数值上限和运行时解码，保留前置钩子修复机会 |

额外通过的对照包括旧轮次回送隔离、连续五次读恢复达到上限、skip 与 failed 的不同诊断、修复数字字符串与阶段隔离、摘要配额失败单独计费、2000 次微任务、null 与 undefined、循环对象拒绝、精确目录搜索、递归 execute 拒绝、外部工具直调拒绝、截断响应不派发。

## 其他实现差异和验收风险

以下来自源码与规范对照。没有动态故障注入证据的项目按静态发现处理。

- **Thread 与宿主。** [输入联合与公开 API](../src/thread.zig#L54) 把取消轮次和摘要拆开，提供 select_model 和外部目录更新，尚无 [通用 configure](rfcs/0001-thread.md#L211) 及 [空闲环境切换事务](rfcs/0006-host.md#L54)。[状态](../src/thread.zig#L266) 把初始发现归为 waiting，规范定义为 running。NativeDriver 有观察回调，但 [遇到 hook 返回 HookUnsupported](../src/native/driver.zig#L463)。低层 step 的双钩子成功不代表高级 SDK 等价。
- **Provider 与请求快照。** [公共流分片](../src/model/stream.zig#L18) 只有 text 和 reasoning，底层 SSE 的参数分片组装不能等同于 [公共规范化流](rfcs/0002-model.md#L115) 对 Item、块序号、refusal、summary 和 arguments 的要求。[Execution 编码](../src/storage/codec.zig#L140) 有来源、选项和重试策略，没有独立的 configRevision。HTTP 来源指纹包含模型定义，改变端点能阻止错误路由，但配置变化后重建旧请求仍需专项验证。
- **工具与脚本。** [钩子载荷](../src/tools.zig#L205) 用结果是否存在推断阶段，缺少父调用身份及显式转换失败回送。[脚本目录](../src/codemode/catalog.zig#L56) 列命名空间名，未建模命名空间描述变更。[原生 Shell](../src/native/shell.zig#L141) 在排空管道时同步调用进度消费者。若消费者阻塞，后续读取会受到影响。[保存输出失败](../src/native/driver.zig#L270) 时没有完整的保留预览、撤回路径并报告降级的流程。
- **存储与上下文。** [普通对话请求](../src/thread.zig#L1378) 直接传活动窗口，工具预览和摘要分块已有上限，缺同一历史结果随目标模型预算重新裁剪的证据。[普通读取](../src/tools/read.zig#L41) 对缺失路径没有消费过期元数据。[CLI](../src/main.zig#L632) 只枚举当前窗口的未处理指导，缺跨段按 ID 查询和分页。缺失状态的现场、过期清理和损坏不能混为一类。
- **MCP、终端和跨平台。** [目录兼容检查](../src/thread/script.zig#L201) 遇到不可用工具时直接生成拒绝或中断，尚缺等待暂离线绑定与明确撤销的完整区分。多 Thread 同时断线重连、事件队列背压、Linux 原生执行、Windows 目标路径、跨进程真实 OAuth 和浏览器宿主均未在本次完整跑通。[CLI 终态](../src/host/cli.zig#L220) 当前只有成功、失败和取消路径，未见 waiting 输出路径。

## 本次执行记录

| 检查 | 结果 |
|---|---|
| 格式、Debug、ReleaseSafe | 格式通过。独立缓存重编译，Debug 和 ReleaseSafe 各 210/210。ReleaseSafe 安装 15/15。未报告泄漏。测试包含 fuzz 入口，本次未做长时间模糊测试 |
| WASI、Linux、QuickJS-ng | WASI 128 通过、30 跳过、0 失败。Linux x86_64 musl 测试二进制交叉构建 9/9，未在 Linux 运行。QuickJS-ng 原生与 WASI 探针通过，两端退出时跟踪的活跃字节均为零 |
| [共享验收](../probes/embed.mjs) | Zig、系统 cc 链接的 C 消费程序和 WASI 共 11 个固定场景，完整有序输出一致。模块 9,472,065 字节，线性内存高水位 6,750,208 字节，本轮驱动报告恢复中位 3.16 ms。Zig 执行真实内存文件工具，C 和 WASI 使用 JS 宿主模拟工具结果 |
| [终端与 MCP](../probes/cli.py)、[配置](../probes/schemas.py) | 本地模拟服务及 PTY 通过，四份已安装 Schema 与 CLI 的 81 个案例一致。未使用真实第三方 MCP 服务 |
| [真实模型](../probes/live.zig) | OpenRouter 上的 DeepSeek V4.1 Flash 1214，responses、snapshot、completions、code 首跑通过。compact 首跑第二次请求出现 TlsInitializationFailed，被映射为 protocol 并结束。独立重跑成功发布摘要、受理输入和指导并回忆正确。五类最终均通过，不据此认定传输稳定 |
| [真实提交长窗口](../probes/window.zig) | 320 轮合成任务写入 84,016,198 字节、11 段。三次独立进程恢复均加载 262,796 字节、5 行，耗时 1638、2331、2109 微秒 |
| [十万行边界](../probes/history_window.py) | 合成段文件，from 在上一段末尾。恢复加载 514 字节、4 行，进程峰值 RSS 2,818,048 字节。移走首段仍能恢复。指针落在非摘要行、行中或已发布边界之外均拒绝，保留原状态。活动字节指载入内核的历史正文，不等于系统调用总读取量 |
| [增补审计](../probes/acceptance.py) | 15 通过、10 项差异。独立命令返回 1，未添加到默认 CI。原有测试通过不抵消差异 |

## 复现

从仓库根目录运行。Schema 探针依赖 README 说明的 jsonschema 环境。下列离线步骤不读取实际模型凭据。

```sh
zig fmt --check build.zig build.zig.zon src probes/kernel.zig probes/native.zig probes/quickjs.zig probes/live.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/c-host zig-out/bin/octoii-reactor.wasm
python3 probes/cli.py
python3 probes/schemas.py zig-out/bin/octoii zig-out/share/octoii
zig build probe -Dquickjs-probe=true
zig build test -Dtarget=wasm32-wasi --summary all
zig build test-bins -Dtarget=x86_64-linux-musl --prefix "$(mktemp -d)"
zig build window-bin -Doptimize=ReleaseSafe
python3 probes/history_window.py
python3 probes/acceptance.py zig-out/bin/c-host
```

长窗口的 seed 与 restore 复现步骤见 [README](../README.md#context-and-forks)。付费测试仅用隔离文件和显式模型绑定，详见 [live.zig](../probes/live.zig)。构建 `zig build live-bin -Doptimize=ReleaseSafe` 后分别将 `OCTOII_LIVE_CASE` 设为 `responses`、`snapshot`、`completions`、`code`、`compact`，运行 `zig-out/bin/octoii-live`。

## 关闭顺序

1. 固化上述两种错误交付的回归断言，统一模型终态准入，修复取消、后置钩子和迟到回执。要求零额外动作，原文不进入下一请求。
2. 修复摘要基线、退避、查询失败和记账。对发布前后、确认丢失、第二次重启使用同一组输入，逐次核对历史和费用。
3. 补齐高级 SDK、环境替换、Schema、进度背压和输出降级，逐条补交矩阵中缺失的测试。只有对应断言通过后才修改验收结论。

[先前版本的历史审计](https://github.com/octoii-works/octoii/blob/b889bc7df6ffdcfa82d3f903f7c1482498139245/docs/ACCEPTANCE.md) 单独保留，不计入本轮证据。
