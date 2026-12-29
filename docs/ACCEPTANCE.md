# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [a4d48bf7](https://github.com/octoii-works/octoii/commit/a4d48bf7562ff1c6665a2007bf516ecba91f0473) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0003 本轮新增 10 项完整证据。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 项，228 项已验证，31 项部分覆盖。文件工具场景仍需在 Windows 宿主实跑 POSIX 目标测试。

[上一轮报告](https://github.com/octoii-works/octoii/blob/a4d48bf7562ff1c6665a2007bf516ecba91f0473/docs/ACCEPTANCE.md)保留提交核实、内存分配失败及追加输入拒绝的验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 14 | 0 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 19 | 0 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 69 | 15 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 43 | 0 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 31 | 0 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 22 | 16 | 0 | 0 | 38 |
| 全部 | 228 | 31 | 0 | 0 | 259 |

## 本轮复验

- **分页与资源释放。** [超长单行](../probes/readers.zig#L494)覆盖末行有无换行、LF 和 CRLF。目录测试复用同一名称缓冲区，按倒序生成 1025 项，再逐页验证顺序。另在文件和目录的第二次读取时注入错误，核对取消、出错和提前停止时的关闭次数。
- **原子编辑。** [两种工具入口](../probes/kernel.zig#L3467)都在同一原文上正序与反序替换相邻片段。每批成功只写一次，失败不写。另测混合换行、BOM、末行无换行、缩进不符和歧义。只根据 grep 命中编辑时保留其他行的新改动。
- **并发写入。** [别名对照](../probes/readers.zig#L669)在首次编辑读取期间暂停，让另一命名空间的同名目标完成写入。原命名空间中不同工作目录的两处修改都保留。
- **路径长度。** [边界测试](../probes/readers.zig#L531)发现拼接过程中补入的分隔符未计入上限，导致 4097 字节路径被接受。[修复](../src/env.zig#L128)在分配前计入分隔符，保留恰好 4096 字节的合法结果。
- **六个内置工具。** [原生消费端](../probes/builtin_tools.py)分别驱动直接调用和 Code Mode。逐一验证参数准入、并行与串行派发、结构化返回值和冷启动重放。文件操作使用内存文件系统，Shell 使用固定回调验证结果编码。独立的 CLI 测试执行实际 Shell 命令。

## 边界和待补证据

本机为 macOS arm64。路径对照覆盖两种目标风格，Windows x64 嵌入程序通过交叉编译。Windows 原生运行仍待 [CI](../.github/workflows/ci.yml) 验证。剩余 31 项分布在 RFC-0003 的工具行为（15 项）和 RFC-0006 的宿主集成（16 项）。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 291 项通过，含 196 项内核、85 项消费端及 10 项 CLI 测试。ReleaseSafe 构建和 CLI 离线回归通过 |
| WASI | 164 项通过，62 项跳过。原生 Zig、C 和 WASI 的 18 条执行轨迹一致 |
| 嵌入接口 | 两种 C 宿主的 62 项嵌入验收、22 组 RFC 探针、16 组恢复测试和 5 组上下文测试输出一致 |

## 复现

在仓库根目录运行。Windows 任务使用对应的 .exe 文件。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/readers.zig probes/native.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
python3 probes/cli.py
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
done
```
