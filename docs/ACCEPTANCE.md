# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [29fbbf3a](https://github.com/octoii-works/octoii/commit/29fbbf3a41bdfcfdc83de031e708a8a6eeb209ee) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**七条此前没有运行证据的场景通过复验。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条，132 条已验证，127 条部分覆盖。全部场景已有运行证据，尚不能签署完整验收。

[上一轮验收报告](https://github.com/octoii-works/octoii/blob/29fbbf3a41bdfcfdc83de031e708a8a6eeb209ee/docs/ACCEPTANCE.md)保留工具预览、命名空间描述、过期诊断等五项修复的验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 10 | 4 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 15 | 4 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 14 | 16 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 45 | 39 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 16 | 27 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 16 | 15 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 16 | 22 | 0 | 0 | 38 |
| 全部 | 132 | 127 | 0 | 0 | 259 |

## 本轮复验

1. **模型请求。** [三条接入路径](../probes/kernel.zig#L2514)对照真实回环 HTTP、复用协议编解码的宿主传输和直接生成类型化响应的外部 Provider。前两者请求字节一致。三者均拒绝缺参 write、派发一次 read 并按调用编号配对。缓存读写、推理、总用量和费用一致，重复终态不重复计费。响应为固定测试数据。
2. **文件写入。** [大小写别名](../probes/readers.zig#L288)通过可控的内存后端模拟。首个创建进入写回调后暂停，同时启动另一种大小写的创建与普通 edit。检查共享互斥锁覆盖读取和写入，两个名字最终只对应一个文件。
3. **Shell。** [工具入口](../probes/kernel.zig#L2473)验证直接和脚本调用均没有截止时间，接受耗时 601 秒的模拟结果且忽略重复交付。[独立长测](../probes/long_shell.py)通过两个真实 CLI 会话验证运行超过十分钟后仍可取消。[退出竞争](../src/native/shell.zig#L192)先确认主进程已经退出，再在后代持有管道时取消，四次保持退出码 7 和原输出。[工作目录](../probes/kernel.zig#L2445)验证省略 cwd 时不继承上一条命令的目录和变量。
4. **存储。** [恰满换段](../src/storage/tests.zig#L1480)使用真实消息和 JSONL 换行填满 8 MiB。仅修改配置不建立新段。助手回复和轮次终态一起写入新段，重新打开保留全部上下文和配置，后续请求不重复写入系统基线。
5. **长轮次。** [100 步测试](../src/storage/tests.zig#L1552)在同一轮中执行 99 次 QuickJS-ng 调用，最后一步为文本回复。按实际估算值选择末十步。验证摘要输入包含原任务及第 80 步指导，发布后、父端恢复、分叉及子端重开均只投影一份摘要、九对工具调用与结果、最终回复。摘要内容由测试注入，本例验证消息边界和恢复。

另有两条原先部分覆盖的场景通过复验。[末次提交挂起](../probes/rfc_audit.py#L436)时，新任务由宿主排队，确认后只启动一次。重复回执不再派发模型请求。[逆序读取](../probes/rfc_audit.py#L462)在第二项结果首次写入候选状态时模拟中断。提交前重启会重试两项，提交后只重试第一项。历史里的两次结果与后续请求均按声明顺序出现一次。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、两类日志同时追加后掉电、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** [A→B→A 对照](../probes/rfc_audit.py#L314)保持配对且 B 未收到测试标记。但首次[组装工具调用](../src/model/stream.zig#L222)已经没有签名。不能据此认定兼容目标可取回原始续传材料。实际输出上限在[协议编码](../src/model/provider.zig#L283)按模型能力计算，[Thread 绑定](../src/model.zig#L36)没有独立的模型输出容量。需要用同一请求验证改配置、重启和原样重试的最终 HTTP 字节。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 高级驱动与裸 step 各有测试，但尚未逐事件对照同一输入下的提交、受理、模型请求及副作用计数。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug、ReleaseSafe 各 242 项通过，含 170 项内核测试、62 项消费端测试、10 项 CLI 测试。格式和 ReleaseSafe 安装通过 |
| 命令行 | 本地 Responses 服务与两个真实 CLI 会话。直接与脚本调用分别运行 602.08 秒和 602.05 秒后成功取消 |
| 嵌入回归 | WASI 通过 138 项、跳过 49 项。两种 C 宿主对 22 组 RFC 探针的输出一致 |
| 范围 | 新增测试未改变产品代码。远端 [CI](https://github.com/octoii-works/octoii/actions/runs/52516361591)对应上一轮已推送的基准 |

## 复现

从仓库根目录运行。常规 CI 执行不依赖墙钟的模拟测试。独立长测只需 Python 3、可用的伪终端、POSIX Shell 和本地回环网络，两条命令并行运行，耗时约十分钟。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/readers.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
python3 probes/long_shell.py
zig build embed
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/octoii-c-probe
```

其他嵌入、浏览器、CLI、OAuth 和配置回归命令见 [CI 工作流](../.github/workflows/ci.yml)。
