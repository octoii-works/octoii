# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [fe52ee89](https://github.com/octoii-works/octoii/commit/fe52ee898de8fd09e8a570c539e64279f4d36d5f) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0003 的 84 项均已验证。本轮另补齐 RFC-0006 的 6 项。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 项，249 项已验证，10 项部分覆盖。

[上一轮报告](https://github.com/octoii-works/octoii/blob/fe52ee898de8fd09e8a570c539e64279f4d36d5f/docs/ACCEPTANCE.md)保留工具 Schema、Code Mode 输出和重放的验证记录。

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
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 28 | 10 | 0 | 0 | 38 |
| 全部 | 249 | 10 | 0 | 0 | 259 |

## 本轮复验

- [原生 Shell](../src/native/shell.zig#L241) 在持续输出和提前关管道后都按时终止并回收进程。环境变量测试区分覆盖、删除和空值。日志写满时仍排空 240005 字节，后代持有管道时限时结束，两种场景均保留尾部和退出码 7。
- [远端模拟宿主](../src/tools/shell_tests.zig#L69) 在进度回调被阻塞时完整捕获 240011 字节。执行端使用真实本机进程，消费端只访问独立目标文件系统。read 读到首行，grep 定位到第 60002 行。[分叉测试](../probes/cli.py#L802) 核对预览中的第 102 至 2100 行和完整文件。
- [模型偏好](../probes/cli.py#L653) 跨进程验证选择、临时覆盖、非法重载、恢复和清除。清除后继承新默认值，选择和清除均不追加历史。终端和单次模式分别验证创建、覆盖和基于最新正文编辑。
- [终端测试](../probes/cli.py#L635) 覆盖窄屏输入、长回复、详情展开、控制字符和属性恢复。[输出管道断开](../probes/cli.py#L714) 发生在 Shell 副作用完成、模型返回最终响应之前。进程非零退出，命令只执行一次。

## 边界和待补证据

完整日志由执行宿主封存。[消费端](../src/tools.zig#L145) 核对目标路径、类型、长度、可读尾部和 EOF。文本最多比对末尾 4096 字节，二进制只检查末字节可读性和 EOF。未通过网络传输整份文件或重新计算全文摘要，无法单靠这一步发现等长的中段改写。写满通过注入 NoSpaceLeft 模拟。

剩余 10 项均在 [RFC-0006](ACCEPTANCE-MATRIX.md#rfc-0006)。优先验证 MCP 的交互与连接生命周期（5 项），其余为跨 Thread 资源释放、Anthropic 预设、指导回执、异步分块读取和跨宿主输出顺序。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 302 项通过，含 204 项内核、87 项消费端和 11 项 CLI 测试 |
| 构建与 CLI | ReleaseSafe 构建 15 步通过。离线 CLI 及 Messages 的断流、错误、长度截止和工具调用均通过 |
| WASI | 167 项通过，65 项按平台跳过，0 项失败 |

## 复现

在仓库根目录运行。CLI 及 Messages 使用本地测试服务，无需模型账号。

```sh
zig fmt --check build.zig src probes/kernel.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi -j2 --summary all
python3 probes/cli.py
python3 probes/messages_retry.py
```
