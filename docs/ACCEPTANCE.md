# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [ab72662c](https://github.com/octoii-works/octoii/commit/ab72662c1f781111dfb90c58c18bdb5d3438e3a5) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0000 的 14 项和 RFC-0001 的 19 项显式验收场景已全部验证。** 本轮补齐两项，并补齐 RFC-0006 的追加输入拒绝场景。[逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 项，218 项已验证，41 项部分覆盖。

[上一轮报告](https://github.com/octoii-works/octoii/blob/ab72662c1f781111dfb90c58c18bdb5d3438e3a5/docs/ACCEPTANCE.md)保留上下文管理、持久化和跨宿主恢复的验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 14 | 0 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 19 | 0 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 59 | 25 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 43 | 0 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 31 | 0 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 22 | 16 | 0 | 0 | 38 |
| 全部 | 218 | 41 | 0 | 0 | 259 |

## 本轮复验

1. **提交确认丢失。** [独立测试入口](../probes/publication.zig)直接调用原生 CLI，在第二次发布 state.json 后让目录同步返回空间不足。驱动重新打开状态并核对提交。核实成功时只派发一次写入。再次同步失败时，[普通输出、JSON 与伪终端](../probes/publication.py)均报告 CommitUnconfirmed，退出码为 2，目标文件未创建。另测 [Store 返回错误身份或无法确认](../probes/kernel.zig#L3267)时保持等待，迟到回执不生效。
2. **内存分配失败。** [逐点测试](../src/thread/allocation_tests.zig)先记录正常执行的分配次数，再让每次运行中的一个分配点失败。覆盖逆序并行读取、后置转换、追加指导、两种存储模式下的脚本子调用和超长输出。重投同一输入后，比较每一批公开事件、动作、候选提交和附件字节。已确认的脚本前缀保留，续算成功后才交付输出。修复了[内存日志](../src/codemode/log.zig#L17)将分配失败报告为 WriteFailed 的问题。
3. **输出编码。** [嵌入接口](../src/embedding.zig#L239)在 JSON 缓冲和附件表各注入一次失败。两次都未暴露部分数据，拒绝新输入，重试编码后交付一次完整结果。
4. **拒绝追加输入。** [原生驱动](../probes/kernel.zig#L3310)之前在查询历史回执失败时提前返回，未执行已排队的模型请求。现在查询失败或输入过大都会立即通知一次拒绝，原任务正常完成后才向调用方返回 InputRejected。

## 边界和待补证据

故障注入使用测试进程独立的 I/O 表和本地模型服务，不占满真实磁盘。分配故障覆盖所列路径中由 Zig 分配器管理的分配点，未模拟 QuickJS-ng 内部的 C 堆耗尽。剩余 41 项分布在 RFC-0003 的工具行为（25 项）和 RFC-0006 的宿主集成（16 项）。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 283 项通过，含 196 项内核、77 项消费端及 10 项 CLI 测试。ReleaseSafe 构建通过 |
| 命令行 | 提交核实探针 5 项通过。CLI 全套离线回归和 Messages 断流、错误、截断、正常工具调用均通过 |
| WASI | 157 项通过，61 项跳过。三组逐分配点重试测试均通过。原生磁盘和终端探针在 macOS 运行 |

## 复现

在仓库根目录运行。所有服务均使用本地测试数据。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/publication.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
zig build publication-bin
python3 probes/publication.py
python3 probes/cli.py
python3 probes/messages_retry.py
```
