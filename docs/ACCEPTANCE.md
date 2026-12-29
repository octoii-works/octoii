# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [2449c5b7](https://github.com/octoii-works/octoii/commit/2449c5b79acb56030587b32e3425ca689f8830df) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0004 的 43 条与 RFC-0005 的 31 条显式场景已逐项验证。** 相比基准新增 19 条完整证据，含 RFC-0006 的跨宿主多步恢复。[逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条，215 条已验证，44 条部分覆盖。

[上一轮报告](https://github.com/octoii-works/octoii/blob/2449c5b79acb56030587b32e3425ca689f8830df/docs/ACCEPTANCE.md)保留模型与 Provider 的验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 13 | 1 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 18 | 1 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 59 | 25 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 43 | 0 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 31 | 0 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 21 | 17 | 0 | 0 | 38 |
| 全部 | 215 | 44 | 0 | 0 | 259 |

## 本轮复验

1. **压缩边界。** [固定预算样本](../src/thread/tests.zig#L697)在 32000 窗口下逐项核对 5000、12000、8000 Token 的完整步骤。尾部输入增加时让出较早的完整步骤，保留全部必要原文。[低收益测试](../probes/context_window.py#L169)每次发布后重启。三次低收益后，本轮暂停自动尝试，硬上限继续生效，新一轮清零。[命令行](../probes/cli.py#L506)在普通模式向 stderr 提示一次，JSON 模式输出一条对应的 progress。
2. **配对与恢复。** [混合批次](../probes/context_window.py#L20)连续执行两批并行读取和一批脚本内并行读取。结果逆序完成，压缩后仍保留完整的脚本调用和结果。[三端对照](../probes/embed.mjs#L414)在提交摘要并发出下一次请求后销毁实例，从 State.compaction 取得 from，只加载后缀和脚本存储。恢复前后的指令、工具目录、消息及 cutoff 一致，下一步脚本能读回原值。
3. **摘要发布。** [小窗口摘要模型](../probes/context_window.py#L92)分三次处理，前两块完成后分别测试继续、取消和切换模型。七类失败候选不移动指针，重启仍可使用旧摘要和原文。输入溢出最多强制压缩并重发一次，输出截断不启动压缩。
4. **指令与技能。** [执行环境测试](../probes/readers.zig#L376)覆盖无 home、空目录、等长替换和取消扫描。两种搜索各命中 96 个子目录，没有触发额外发现。[交互式重载](../probes/cli.py#L540)对照四个同名技能源，确认失败后仍使用原模型和已选技能，脚本未运行。

### 持久化与恢复

- **写权交接。** [两个磁盘实例](../src/storage/tests.zig#L1608)复现了同一锁文件被新写者取得后，旧写者仍能在原位置提交的问题。现在重新打开时写入独立的持锁标识，校验文件身份、标识和独占状态。失去写权的实例不能发布或释放未确认动作。
- **发布边界。** [故障注入](../src/storage/faults.zig#L68)只替换测试实例的 I/O 表。临时文件实际写入一半后报告空间不足，另对历史文件、历史目录、临时状态文件、状态目录的同步和改名逐点注错。状态改名后的目录同步失败按结果未知处理，先核实再允许继续。[UTF-8 矩阵](../src/storage/faults.zig#L132)验证确认边界内外不同的处理方式。
- **同一执行连续中断。** [脚本恢复](../probes/kernel.zig#L3026)在发布前保留交付日志，发布后回收孤立日志。两次重启只产生一份脚本结果。[父子发现](../probes/kernel.zig#L3086)并行核对两个项目的指令、工具与绑定。
- **大结果与图片。** [本地快照校验](../src/native/attachments.zig#L109)只访问活跃后缀及待处理执行引用的图片和 Code Mode 全文。按内容引用去重，使用有界缓冲校验文件。缺失、等长替换及仅由[执行日志](../probes/kernel.zig#L3214)持有的图片都有冷启动测试。远端 Shell 路径由原执行环境管理。

## 正文边界和待补证据

- **Thread 与持久化。** 磁盘写满由本地 I/O 注错模拟，未实际占满磁盘或断电。还需验证真实 CLI 在提交核实失败时的退出行为，以及脚本与并行变更的逐分配点失败回滚。
- **Provider 与上下文。** 签名隔离使用外部 Provider 的规范化响应。内置 HTTP 适配器没有承诺转发任意厂商字段。精确边界样本按内核估算规则构造，真实供应商计量单独验证。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 三端驱动对照使用固定脚本。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 276 项通过，含 191 项内核、75 项消费端及 10 项 CLI 测试。ReleaseSafe 构建通过 |
| 长线程 | 保留十万条已压缩记录或移走最旧段时，均读取 514 字节、4 条活跃记录。另验证三个非法指针报错且保留状态 |
| CLI | 本地 Responses 和 Messages 服务、交互式重载、普通输出、JSON 事件、恢复及 MCP 回归通过 |
| 嵌入与宿主 | WASI 通过 152 项、跳过 59 项。Zig、C、WASI 的 18 条执行轨迹一致。两种 C 宿主的 62 项嵌入验收、22 组 RFC 探针、16 组恢复测试及 5 组上下文测试输出一致 |
| 实际模型 | OpenRouter 上的 DeepSeek V4.1 Flash 1214 通过 compact 场景，在隔离样本中完成读取、编辑、复查、摘要发布和下一轮无工具回忆 |
| 范围 | 本轮在本机复验。跨宿主对照使用 WASI，未重跑浏览器及其他操作系统的原生任务 |

## 复现

在仓库根目录运行。冷启动探针使用本地 stdio MCP 测试服务，无需外部账号。跨平台嵌入对照和其他宿主测试详见 [CI 工作流](../.github/workflows/ci.yml)。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/readers.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
zig build window-bin
python3 probes/history_window.py
python3 probes/cli.py
python3 probes/messages_retry.py
zig build embed
zig build embed -Dtarget=wasm32-wasi
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/c-host zig-out/bin/octoii-reactor.wasm
python3 probes/rfc_audit.py zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/octoii-c-probe
python3 probes/acceptance.py zig-out/bin/c-host
python3 probes/acceptance.py zig-out/bin/octoii-c-probe
python3 probes/hook_recovery.py zig-out/bin/c-host
python3 probes/hook_recovery.py zig-out/bin/octoii-c-probe
python3 probes/context_window.py zig-out/bin/c-host
python3 probes/context_window.py zig-out/bin/octoii-c-probe
```
