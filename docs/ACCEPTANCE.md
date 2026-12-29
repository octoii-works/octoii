# Octoii 全量 RFC 验收审计

2026-12-29 · [65380dba](https://github.com/octoii-works/octoii/commit/65380dbaae0833df7f3cd501b6046badb2fc9255) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**暂不签署完整验收。** 七份已批准 RFC 共 259 条显式验收场景。117 条已验证，131 条只有部分证据，4 条存在偏差，7 条未验证。正文另有一处复现的输出预览超限。建议先解决会中止任务的小窗口问题，再处理结果边界与工具目录。

本次新增测试和文档，未修改运行时代码或 RFC。当前[逐项矩阵](ACCEPTANCE-MATRIX.md)替代原始判定。[原始审计与前八轮复验](https://github.com/octoii-works/octoii/blob/65380dbaae0833df7f3cd501b6046badb2fc9255/docs/ACCEPTANCE.md)和[旧矩阵](https://github.com/octoii-works/octoii/blob/65380dbaae0833df7f3cd501b6046badb2fc9255/docs/ACCEPTANCE-MATRIX.md)保留在本次审计前的提交中。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 10 | 4 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 13 | 6 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 13 | 16 | 0 | 1 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 37 | 41 | 2 | 4 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 15 | 27 | 0 | 1 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 13 | 15 | 2 | 1 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 16 | 22 | 0 | 0 | 38 |
| 全部 | 117 | 131 | 4 | 7 | 259 |

相对旧矩阵的 70 条已验证，本轮新增 47 条。原 19 条偏差中，8 条已验证，8 条仍待补充证据，3 条仍有偏差。另有一条此前未验证的 grep 用例实测失败。条目数量不代表工程完成百分比。正文的接口、容量和时序组合多于表内案例。

## 需要修复的行为

### 1. 切换小窗口模型后，已有工具结果可能导致任务直接失败

[判据](rfcs/0005-context.md#L254) · [复现](../probes/rfc_audit.py#L228) · [预算调度](../src/thread/schedule.zig#L54) · [模型请求](../src/thread.zig#L1634)

在 200,000 Token 窗口上发出 read，工具结果返回前改用 4,096 Token 的模型。500 字节的对照组会生成后续请求。换成 50,000 字节的 ASCII 结果后，原文写入 History，随后出现 `tool_end → committed → step_end → committed → turn_end(failed)`，没有后续对话或摘要请求。结果本身低于 50 KiB。对话请求直接使用活动消息，缺少按目标预算缩减已有结果的步骤。

建议在预算判定前生成独立的目标模型投影，保护调用配对、状态、关键文本和引用。复验应同时检查小窗口能继续、切回大窗口能重新投影、压缩及分叉不改写原结果。若必要输入本身无法容纳，仍应明确报告预算不足。

### 2. 后置钩子替换模型文本后，字节和行数限制失效

[正文要求](rfcs/0003-tools.md#L143) · [补丁要求](rfcs/0003-tools.md#L517) · [复现](../probes/rfc_audit.py#L307) · [转换实现](../src/thread/dispatch.zig#L312)

原始 read 返回短文本。后置钩子仅改 output，分别提供 60,000 字节和 2,101 行。两次后续模型请求均含完整替换文本，超过 50 KiB 或 2,000 行的默认限制。该问题位于最终交付边界，和第 1 项的模型预算是两项独立检查。它不改变对禁止修改 status、usage 和失败时隐藏原文等独立条款的判断。

建议在应用补丁后再次限制最终可见内容。只裁剪模型预览，保留真实状态和用量，禁止回退到未转换的原文。复验分别覆盖字节、行数、多块合计、UTF-8 和脚本值。

### 3. grep 长行预览丢失命中的最后一个字符

[判据](rfcs/0003-tools.md#L677) · [复现](../probes/rfc_audit.py#L213) · [截取逻辑](../src/tools/search.zig#L90)

真实内置 grep 搜索单行末尾的 `hit`。前缀由 1,050 个 ASCII 字符组成时成功，换成 1,050 个“界”后，预览仍为合法的 512 字节 UTF-8，但只保留 `hi`。起点为避开续字节向前移动后，终点也跟着左移。建议先锁定命中区间，再在剩余预算内调整左右边界。独立的 [140 条长路径分页测试](../probes/readers.zig#L242)核对了每页路径、顺序、继续偏移与末页，分页通过不能证明匹配片段保留。

### 4. Code Mode 缺少命名空间描述

[判据](rfcs/0003-tools.md#L686) · [目录要求](rfcs/0003-tools.md#L421) · [目录生成](../src/codemode/catalog.zig#L61)

静态核对显示宿主只能注册工具及名称，提示区按首个点分组后只写命名空间名称。缺少可独立设置、修改并触发 codemode 差量的描述字段。工具自身的 description 不能替代该字段。复验应区分描述变化、同一命名空间内部工具增删、最后一个工具撤下，且原脚本仍使用冻结目录。

### 5. 普通文件读取无法区分日志过期和意外缺失

[判据](rfcs/0005-context.md#L257) · [输出元数据](../src/storage/outputs.zig#L134) · [读取入口](../src/tools/read.zig#L38)

分叉会识别过期标记并移除文件依赖。普通 read 路径只向文件系统打开路径，未查询该输出的清理记录。文件消失后不能根据相同的缺失错误判断原因。这是静态接口差异。复验应对同一工作区分别执行正常回收、到期前意外删除和普通路径不存在，并核对用户诊断；不能只凭时间猜测。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、两类日志同时追加后掉电、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** [A→B→A 对照](../probes/rfc_audit.py#L288)保持配对且 B 未收到测试标记。但首次[组装工具调用](../src/model/stream.zig#L222)已经没有签名。不能据此认定兼容目标可取回原始续传材料。实际输出上限在[协议编码](../src/model/provider.zig#L283)按模型能力计算，[Thread 绑定](../src/model.zig#L36)没有独立的模型输出容量。需要用同一请求验证改配置、重启和原样重试的最终 HTTP 字节。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 高级驱动与裸 step 各有测试，但尚未逐事件对照同一输入下的提交、受理、模型请求及副作用计数。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。
- **七条完全未验证。** 三种 Provider 传输的等价用量与准入，大小写别名并发建文件，无超时执行超过十分钟，自然退出与取消竞争，显式 cwd 后再省略，末段恰满 8 MiB 后只改配置再追加两行，百步长轮次只留最后十步的恢复与分叉。其余 131 条部分证据的缺项见矩阵最后一列。

## 执行记录

| 验证面 | 本次结果 |
|---|---|
| 原生 Zig | 基准 Debug 和 ReleaseSafe 各 232 项。新增 3 项测试后各 235 项。格式、工作流静态检查与 ReleaseSafe 安装通过 |
| WASI 和 QuickJS-ng | 137 项通过，44 项跳过。独立 QuickJS-ng 原生和 WASI 探针退出时活跃分配均为 0 |
| 嵌入 | Zig、系统 cc 链接的 C 和 Node WASI 的 17 条轨迹一致。两个 C 消费程序的 62 项输出相同。Chrome 核对 596 帧、31 个实例、12 次恢复和 12 个旧回复。Wasm 模块 9,710,697 字节，Node 线性内存峰值 6,881,280 字节，本轮恢复中位 5.31 ms |
| 原生宿主 | PTY、CLI、MCP、81 项配置对照、OAuth 多进程刷新及自定义凭据存储通过。传输和签发使用本地合成服务 |
| 模型实测 | OpenRouter 上 DeepSeek V4.1 Flash 1214 的 native、responses、snapshot、completions、code 和 compact 六组均通过。Messages 为本地测试 |
| 长窗口 | 320 轮共 84,016,198 字节、11 段。三次恢复均读入 262,796 字节、5 行，耗时 1,995、5,378、16,392 微秒。十万条旧记录场景读入 514 字节、4 行，峰值 RSS 2,883,584 字节。此处读入量指活动历史正文 |
| 补充审计 | 18 组中 15 组通过，3 组复现偏差。含并行 100 次读取、同键查询排队、后置转换与跨重启计量。两项静态接口差异未算入运行失败数 |
| 平台范围 | 本机执行 macOS arm64，新增测试另交叉编译为 Linux x86_64 musl。[远端 CI](https://github.com/octoii-works/octoii/actions/runs/52508286590)验证推送时的基准，未包含本地新增测试。Ubuntu 验证及 Windows 嵌入任务通过，macOS 任务因托管 Runner 容量不足在启动前取消。Windows 嵌入任务不覆盖 Windows 原生 CLI 或 Shell |

## 复现

从仓库根目录运行。使用 Zig 0.17.1、Node.js 24 或更高版本、Python 3、系统 cc、OpenSSL、Chrome 和 jsonschema。常规检查按 [CI 工作流](../.github/workflows/ci.yml)执行。以下是最短复核路径。

```sh
zig fmt --check build.zig src probes/kernel.zig probes/readers.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
python3 probes/acceptance.py zig-out/bin/c-host
python3 probes/browser.py
python3 probes/cli.py
zig build oauth-bin
python3 probes/oauth.py
zig build window-bin -Doptimize=ReleaseSafe
python3 probes/history_window.py
python3 probes/rfc_audit.py
```

最后一条是独立的 [RFC 差异探针](../probes/rfc_audit.py)，当前应打印三个 GAP 并返回 1。未将已知失败混入常规 CI。真实模型测试会产生 API 费用，见 [README](../README.md#models-and-http)。先修复第 1、2 项，再复核声明、过期语义与检索边界。重新签署前需关闭明确偏差，并为其余场景补证或通过 RFC 正式调整范围。
