# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [8ba50b78](https://github.com/octoii-works/octoii/commit/8ba50b78ecc8a915265ec1d54e23222592cb36dd) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**本轮补齐 22 条验收场景，修复一处 Code Mode 声明重复写入。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条，154 条已验证，105 条部分覆盖。完整验收仍待补证。

[上一轮报告](https://github.com/octoii-works/octoii/blob/8ba50b78ecc8a915265ec1d54e23222592cb36dd/docs/ACCEPTANCE.md)保留七条缺少运行证据的场景及两条提交时序测试的复验记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 11 | 3 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 17 | 2 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 16 | 14 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 45 | 39 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 30 | 13 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 19 | 12 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 16 | 22 | 0 | 0 | 38 |
| 全部 | 154 | 105 | 0 | 0 | 259 |

## 本轮复验

1. **系统声明。** 没有 ExecutionEnv 的 Thread 恢复后，旧实现用空目录计算声明差量，导致目录未变时多写一条清空 Code Mode 的系统记录。[修复](../src/thread.zig#L1060)使第一次刷新也使用当前工具目录。[回归测试](../src/storage/recovery_tests.zig#L170)覆盖多次目录变更、保留区间中的旧声明、压缩后改配置、请求发布但尚未派发时重启，以及独立分叉。再次请求时不追加相同声明。
2. **指导与消息顺序。** [带图片的指导](../src/storage/recovery_tests.zig#L33)分别在历史写完、状态文件替换后中断。根据已发布状态决定是否仍需注入，重复提交相同 RequestId 返回原回执。[工具结果与指导](../src/storage/recovery_tests.zig#L324)在时间回拨时仍按文件顺序排列。逐行对照父子消息的编码时保留原 ID、时间戳和调用配对，子端去除父端请求键。[未处理的指导](../src/storage/recovery_tests.zig#L113)可在后续轮次完成并压缩后按原 ID 查询。
3. **轮次与计费。** [第十次读取期间](../src/storage/recovery_tests.zig#L436)插入两条指导和两次压缩请求。工具配对后只启动一次摘要，恢复后可在原轮次继续追加指导。[分块摘要](../src/storage/recovery_tests.zig#L375)丢失最后一块的确认，核实后重复确认不重复计费，子端统计从零开始。
4. **物理换段。** [工具调用与结果跨段](../src/storage/recovery_tests.zig#L541)时，丢失确认、核实、重复确认和重启不会改写封存段或重复注入指导。[压缩期间接受新任务](../src/storage/recovery_tests.zig#L613)后，新任务位于第二段的摘要标记之前。恢复从第一段末尾继续，保留这条任务。
5. **脚本持久化。** [两类日志已写入](../src/storage/recovery_tests.zig#L662)但 State 未发布时，重启只接受已确认范围。[连续交付 100 次结果](../src/storage/recovery_tests.zig#L707)只写一次启动记录，逐次核对日志偏移和同一 Store 引用。压缩、分叉并在子端删除键后，重新打开两端检查值互不影响。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** [A→B→A 对照](../probes/rfc_audit.py#L314)保持配对且 B 未收到测试标记。但首次[组装工具调用](../src/model/stream.zig#L222)已经没有签名。不能据此认定兼容目标可取回原始续传材料。实际输出上限在[协议编码](../src/model/provider.zig#L283)按模型能力计算，[Thread 绑定](../src/model.zig#L36)没有独立的模型输出容量。需要用同一请求验证改配置、重启和原样重试的最终 HTTP 字节。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 高级驱动与裸 step 各有测试，但尚未逐事件对照同一输入下的提交、受理、模型请求及副作用计数。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 252 项通过，包含 180 项内核、62 项消费端及 10 项 CLI 测试。格式检查和 ReleaseSafe 安装通过 |
| 嵌入与宿主 | WASI 通过 138 项、跳过 49 项。两种 C 宿主的 22 组 RFC 探针输出相同，独立 C 消费端的 62 项验收及 CLI 回归通过 |
| 验证范围 | 十个新增测试使用原生磁盘宿主和固定的模型响应。重启通过丢弃运行时并重新装载已发布状态模拟。远端 [CI](https://github.com/octoii-works/octoii/actions/runs/52519831405)对应本轮修复前的基准 |

## 复现

在仓库根目录运行。磁盘恢复测试随原生测试执行。跨平台嵌入对照和其他宿主测试详见 [CI 工作流](../.github/workflows/ci.yml)。

```sh
zig fmt --check build.zig src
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
```
