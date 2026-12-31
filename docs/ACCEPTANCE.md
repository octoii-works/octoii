# Octoii 全量 RFC 验收审计

2026-12-31 · 基准 [f261c70f](https://github.com/octoii-works/octoii/commit/f261c70f2da68b6c48e1e059e6630a58edd5a632) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**本轮补齐 RFC-0006 剩余全部 10 项（含上批 7 项与本批 3 项），七份 RFC 共 259/259 项已全部验证。** [逐项矩阵](ACCEPTANCE-MATRIX.md)中无部分覆盖、偏差或未验证条目。

[上一轮报告](https://github.com/octoii-works/octoii/blob/f261c70f2da68b6c48e1e059e6630a58edd5a632/docs/ACCEPTANCE.md)保留 Shell、模型偏好和终端交互的验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 14 | 0 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 19 | 0 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 84 | 0 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 43 | 0 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 31 | 0 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 38 | 0 | 0 | 0 | 38 |
| 全部 | 259 | 0 | 0 | 0 | 259 |

## 本轮复验

- [首轮等待](../src/mcp.zig#L1660)先验证三个并发服务共用 300 ms 宽限期且后续 `reconnectBackground` 不再等待，再验证 250 ms 延迟就绪的服务在 700 ms 同一绝对截止时间内不给阻塞同伴重置宽限期。[CLI](../probes/cli.py#L1226) 另用默认期限核对初始提示词、脚本查询和迟到服务的发布。取消后启动的替代连接被阻塞时，下一轮仍可完成。[慢服务停止回归](../src/mcp.zig#L1732)在首帧探测与 `tools/list` 阻塞点验证立即关闭时通过唤醒 `probe_ready` 和关闭 `replies` 快速解除 `pending` 且不卡死，连续复跑多轮通过。
- [断线与共享](../src/mcp.zig#L1494)分别在分页期间和完整旧目录送达前标记连接失效。两个 Thread 都撤下旧工具，并发重连只新建一个进程。[三服务测试](../probes/cli.py#L1201)在一个目录第二页失败时完整替换另一个目录，第三个服务仍可调用。前后两段脚本分别核对名称及结果。
- [表单与取消](../src/host/interaction.zig#L136)验证父操作取消后不接收编辑器迟交的答案。[共享非交互连接](../src/mcp.zig#L1601)上两次并发调用使用相同 Ticket，发起表单的调用收到 input_required，另一个调用正常完成。[URL 测试](../src/host/interaction.zig#L168)核对拒绝、取消和接受的协议响应。同意导航后服务断线，调用仍报告中断。
- [共享执行环境](../probes/readers.zig#L709)保留一个打开的文件、一个运行中的命令和一条进行中的 MCP 请求，释放同根目录下另一个 Thread，再核对全部结果。[分块测试](../probes/kernel.zig#L3660)让目录先返回，文件按 1、3、4096 字节分块。实际读取次数不同，结构化结果、模型文本及 Thread 动作数量一致。
- [Anthropic 预设](../src/host/config.zig#L437)仅配置模型、contextWindow 与合成环境变量 `ANTHROPIC_API_KEY`，经[本地 TLS 代理与凭据探针](../probes/oauth.py#L254)核对真实发出的 `POST https://api.anthropic.com/v1/messages`、`Host: api.anthropic.com`、无重复路径、`x-api-key`、`anthropic-version: 2023-06-01`、`Content-Type: application/json` 且不附带 `Authorization`。SSE 流式回复正常完成；401 时立即以认证失败收尾，不重试也不切协议，合成密钥未进入请求体、事件、诊断或磁盘文件。
- [指导展示去重与注入更新](../src/host/tool_report.zig#L564)在内存与持久化双路径上验证同一 `RequestId` 指导的初次受理、重复提交与后续注入三次输出，并覆盖[同轮分批超 128 条](../src/host/tool_report.zig#L718)、旧轮次及重启后重复回执、[durable 临时并行读取下的非空 committed 受理](../src/host/tool_report.zig#L846)与[真实 PTY 单次受理和同 ID 注入更新](../probes/cli.py#L1351)；[宿主展示层](../src/host/cli.zig#L151)与交互驱动统一受理提示来源，保留独立压缩新任务的 `Task accepted.` 与无显示观察者 SDK 的回退通知。
- [跨宿主输出数组消费](../probes/kernel.zig#L3736)在 SDK（`Thread.step` 与 `NativeDriver`）、[独立 C 消费端](../probes/embed.c#L105)、[Node WASI](../probes/embed.mjs#L527) 与 [Chrome 浏览器](../probes/browser.html#L97) 上对照同一场景的空数组、纯事件、纯动作及交错输出（含并行读取的 `event:message_end -> event:tool_start -> effect:tool -> event:tool_start -> effect:tool` 与取消交错序列）。三端 19 组轨迹消费顺序逐项一致，立即完成的动作排队回送不重入，观察者重入返回 `Busy`，借用缓冲在后续 `step` 与 Wasm 线性内存增长前完成复制且保持完整。

## 边界说明

- Anthropic 预设网络轨迹使用本机受信任临时 CA 与本地 TLS 代理拦截发往 `https://api.anthropic.com/v1/messages` 的真实 `HttpProvider` 请求，使用合成密钥，未访问外部线上 API。
- URL 交互用例通过本地可执行程序记录启动次数和参数，覆盖 CLI 到系统打开程序的调用边界。未打开真实浏览器，也未访问外部服务。共享 Client 仅服务非交互宿主，交互回调使用独立连接。300 ms 用例允许进程调度误差，等待预算按单一绝对截止时间计算。
- 真实十分钟超时边界测试需单独执行 `python3 probes/long_shell.py`，未计入日常快速回归。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 313 项通过，含 208 项内核、90 项消费端和 15 项 CLI 测试（另连续 5 轮复跑全部 208 项内核测试通过） |
| WASI 单测 | 169 项通过，67 项按平台跳过，0 项失败 |
| 凭据与 Anthropic 预设 | ReleaseSafe `octoii-oauth-probe` + `probes/oauth.py` 全部通过（Provider/MCP OAuth、自定义存储与未修改 Anthropic 预设 200 SSE / 401） |
| 多宿主嵌入 | ReleaseSafe Zig、C（含 `--check-consumption`）、Node WASI 19 组轨迹全一致；Chrome 逐帧核对 656 帧、34 实例、13 次恢复、12 次旧回调丢弃通过 |
| 构建与 CLI | ReleaseSafe 构建通过；离线 CLI（含真实 PTY 指导单次受理与同 ID 注入更新）及 Messages 全部通过 |

## 复现

在仓库根目录运行。全部用例均使用本地测试服务与合成凭据，无需外部模型账号。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/readers.zig probes/oauth.zig probes/credentials.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi -j2 --summary all
zig build oauth-bin -Doptimize=ReleaseSafe
python3 probes/oauth.py
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe -j2
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/octoii-c-probe zig-out/bin/octoii-reactor.wasm
python3 probes/browser.py
python3 probes/cli.py
python3 probes/messages_retry.py
```
