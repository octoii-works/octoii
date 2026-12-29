# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [8ffb87c2](https://github.com/octoii-works/octoii/commit/8ffb87c277a2529be6285a49104fe314bcd6c3bc) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0003 本轮补齐 11 项验收证据。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 项，239 项已验证，20 项部分覆盖。

[上一轮报告](https://github.com/octoii-works/octoii/blob/8ffb87c277a2529be6285a49104fe314bcd6c3bc/docs/ACCEPTANCE.md)保留文件工具、分页与并发写入的验证记录。[基准提交的 Windows CI](https://github.com/octoii-works/octoii/actions/runs/52548790624/job/162585351419)已通过两种目标路径的实跑对照。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 14 | 0 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 19 | 0 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 80 | 4 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 43 | 0 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 31 | 0 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 22 | 16 | 0 | 0 | 38 |
| 全部 | 239 | 20 | 0 | 0 | 259 |

## 本轮复验

- **Schema。** [类型解码和声明](../src/tools.zig#L442)共用字段名转换规则，覆盖可空与可省略的区别、默认值和整数边界。[测试 Provider](../probes/kernel.zig#L3559)仅向模型展示 object，内核仍按原定义拒绝越界读取和带未知字段的写入。外部工具的[签名测试](../probes/code_mode.py#L13)覆盖重复引用、递归、嵌套 JSON Pointer 和组合类型，检查原始目录且监测远程引用是否建立连接。
- **图文与日志。** [同一脚本](../probes/code_mode.py#L56)在子调用结果已确认、Promise 尚未恢复时替换消费端进程。成功和抛错分别测试进度开关。两组图文顺序不变，控制台日志只在末尾出现一次。失败保留已有内容，未发布脚本 Store 变更。
- **重放与资源。** [计算额度](../probes/code_mode.py#L104)测试在宿主时间推进 24 小时后比较原 VM 与重建 VM。短任务均成功，长任务均在后半段用尽预算。另测实际 QuickJS-ng 堆分配、同步循环、持续微任务和超量日志。每次失败后均能在同一 Thread 发起下一次脚本。输入或输出 Schema 变化后，待决调用不再派发。
- **工具结果。** [同一条 edit 结果](../src/host/tool_report.zig#L386)的终端预览采用实际返回的 diff。Responses、Completions 和 Messages 编码都保留摘要和必要诊断，排除 UI 详情。[MCP 联合测试](../probes/cli.py#L1501)同时核对两个服务的同名工具、相同资源 URI 和按方法区分的分页游标。

[100 个并行读取样本](../probes/rfc_audit.py#L183)在最多 8 个并发槽位下完成 100 次交付。从首条任务到下一次模型请求，共 303 次逻辑提交，历史 5490 字节，执行日志累计追加 28860 字节，单份 State 峰值 3058 字节。这里计量的是协议载荷，未计入文件系统开销。

## 边界和待补证据

长等待采用注入的逻辑时间。堆上限测试使用真实 QuickJS-ng 分配，超过上限时当前诊断为通用 ScriptError。Windows 的通过记录对应基准提交。本轮改动的原生验证平台是 macOS arm64。剩余 20 项分布在 RFC-0003 的 Shell 行为（4 项）和 RFC-0006 的宿主集成（16 项）。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 294 项通过，含 197 项内核、86 项消费端和 11 项 CLI 测试。ReleaseSafe 构建、CLI 和 Messages 离线回归通过 |
| WASI | 165 项通过，63 项跳过。原生 Zig、C 和 WASI 的 18 条执行轨迹一致 |
| 嵌入接口 | 两种 C 宿主的 62 项嵌入验收、22 组 RFC 探针、16 组恢复测试、5 组上下文和 5 组 Code Mode 测试输出一致 |

## 复现

在仓库根目录运行。故障与重放测试采用本地样本，无需外部账号。

```sh
zig fmt --check build.zig src probes/kernel.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
python3 probes/cli.py
python3 probes/messages_retry.py
zig build embed
python3 probes/builtin_tools.py zig-out/bin/octoii-native-probe
zig build embed -Dtarget=wasm32-wasi
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/c-host zig-out/bin/octoii-reactor.wasm
for host in zig-out/bin/c-host zig-out/bin/octoii-c-probe; do
    python3 probes/acceptance.py "$host"
    python3 probes/rfc_audit.py "$host"
    python3 probes/hook_recovery.py "$host"
    python3 probes/context_window.py "$host"
    python3 probes/code_mode.py "$host"
done
```
