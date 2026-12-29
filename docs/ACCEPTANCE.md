# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [d2ea466d](https://github.com/octoii-works/octoii/commit/d2ea466d99107dcb7ecd7978e95d93fec5af6096) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**本轮补齐 28 条验收场景，修复取消恢复时丢失未知副作用诊断的问题。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条，182 条已验证，77 条部分覆盖。完整验收仍待补证。

[上一轮报告](https://github.com/octoii-works/octoii/blob/d2ea466d99107dcb7ecd7978e95d93fec5af6096/docs/ACCEPTANCE.md)保留 Thread 持久化、分叉和压缩复验记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 13 | 1 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 18 | 1 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 16 | 14 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 59 | 25 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 37 | 6 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 19 | 12 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 20 | 18 | 0 | 0 | 38 |
| 全部 | 182 | 77 | 0 | 0 | 259 |

## 本轮复验

1. **取消中的外部调用。** 原实现重启时把父 execute 一律标为 cancelled，掩盖结果未知的子调用。[修复](../src/thread/script.zig#L193)在恢复已取消的脚本时检查持久化意图。只要有运行中的 unsafe 子调用，就为父项记录一次 interrupted，提示操作可能已生效。仅剩安全读取时记录 cancelled。两种情况下 Turn 都以 cancelled 收尾，不恢复脚本运行。[跨进程测试](../probes/hook_recovery.py#L168)覆盖单独调用、混合并发、迟到回执和第二次重启。
2. **钩子和交付。** [写入检查与前置改参](../probes/hook_recovery.py#L102)覆盖检查中和运行中的重启。[后置转换](../probes/hook_recovery.py#L132)分别在转换前和发布后重启，核对成功、拒绝和用量。[脚本交付](../probes/hook_recovery.py#L247)复用已保存的值或拒绝，区分省略、显式 null 和超限。脚本的第二次同参调用使用独立身份。
3. **确认丢失。** [stdio MCP 计数服务](../probes/hook_recovery.py#L200)区分派发前中断和副作用已生效两种情况。两次恢复都不会重发。[真实 CLI 测试](../probes/cli.py#L1286)在 Shell 和 MCP 写入记录后终止打印模式进程，重新打开原 Thread，验证工具执行一次、模型收到中断诊断、最终退出成功。
4. **宿主一致性。** [NativeDriver 与 step](../probes/kernel.zig#L2715)对照同一脚本在父、子钩子下的事件类型序列、提交版本、输入回执、派发 Ticket、两次模型请求字节和一次外部副作用。[三种进度投递方式](../probes/hook_recovery.py#L354)对照历史、执行日志、状态和后续模型输入。
5. **执行环境与工具目录。** [待处理工作期间](../probes/hook_recovery.py#L445)拒绝切换执行环境。[只读虚拟工作区](../probes/hook_recovery.py#L468)核对首次指令和技能发现、子目录规则与工具可见性。[目录和策略变更](../probes/hook_recovery.py#L293)验证同名工具按完整名称路由，重放策略放宽不会自动授权重试。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** [A→B→A 对照](../probes/rfc_audit.py#L314)保持配对且 B 未收到测试标记。但首次[组装工具调用](../src/model/stream.zig#L222)已经没有签名。不能据此认定兼容目标可取回原始续传材料。实际输出上限在[协议编码](../src/model/provider.zig#L283)按模型能力计算，[Thread 绑定](../src/model.zig#L36)没有独立的模型输出容量。需要用同一请求验证改配置、重启和原样重试的最终 HTTP 字节。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 驱动对照使用固定脚本，仍需跨 Zig、C 和 Wasm 核对压缩后多步恢复的事件与窗口。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 255 项通过，含 180 项内核、65 项消费端、10 项 CLI 测试。格式、工作流检查和 ReleaseSafe 安装通过 |
| 嵌入与宿主 | WASI 通过 140 项、跳过 50 项。Zig、C、WASI 的 17 条执行轨迹一致。两个 C 宿主的 16 组新增测试、22 组 RFC 探针和 62 项嵌入测试输出相同，CLI 回归通过 |
| 范围 | 嵌入测试通过替换消费进程和保留已发布字节模拟重启，CLI 使用临时目录和本地测试服务。远端 [CI](https://github.com/octoii-works/octoii/actions/runs/52525128763)对应本轮修复前的基准 |

## 复现

在仓库根目录运行。冷启动探针使用本地 stdio MCP 测试服务，无需外部账号。跨平台嵌入对照和其他宿主测试详见 [CI 工作流](../.github/workflows/ci.yml)。

```sh
zig fmt --check build.zig src probes/kernel.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
python3 probes/cli.py
zig build embed
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/octoii-c-probe
python3 probes/acceptance.py zig-out/bin/c-host
python3 probes/hook_recovery.py zig-out/bin/c-host
python3 probes/hook_recovery.py zig-out/bin/octoii-c-probe
```
