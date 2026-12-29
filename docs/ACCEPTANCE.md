# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [1c0a7181](https://github.com/octoii-works/octoii/commit/1c0a7181181f46bf26ab007bdd33313223846c57) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**五项问题复验通过，完整验收仍待补证。** [逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条显式场景，123 条已验证，129 条部分覆盖，7 条未验证。原审计的 4 条偏差已转为已验证，另有 2 条部分覆盖的目录用例补齐了重放证据。后置钩子的输出上限属于正文约束，单独计入复验，不计入 259 条。

[修复前的报告](https://github.com/octoii-works/octoii/blob/1c0a7181181f46bf26ab007bdd33313223846c57/docs/ACCEPTANCE.md)保留复现步骤和原始判定。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 10 | 4 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 13 | 6 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 13 | 16 | 0 | 1 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 41 | 39 | 0 | 4 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 15 | 27 | 0 | 1 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 15 | 15 | 0 | 1 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 16 | 22 | 0 | 0 | 38 |
| 全部 | 123 | 129 | 0 | 7 | 259 |

## 本轮复验

1. **小窗口重投影。** [切换模型](../probes/rfc_audit.py#L229)时保留 500 字节对照组原文，50,000 字节的工具结果在 4,096 Token 窗口中保留首尾、状态和调用配对。[调度器](../src/thread/schedule.zig#L75)只缩短请求内的工具文本，将上限存入 `execution.previewBytes`。重启、网络失败后更改配置再重试的输入一致。压缩先前步骤后，大窗口请求仍能取得完整结果。未验证每种协议的最终 HTTP 字节。
2. **钩子输出上限。** [最终工具预览](../src/thread/preview.zig#L59)对多个文本块合计执行 50 KiB、2,000 行限制。[探针](../probes/rfc_audit.py#L333)覆盖 60,000 字节、2,101 行和多块 UTF-8。状态和用量保持不变，原文未重新暴露。[脚本取值](../probes/rfc_audit.py#L129)单独验证结构化结果不受输出替换影响。
3. **grep 长行。** [UTF-8 截取](../src/tools/search.zig#L91)在起点落入续字节时向右对齐，并限制终点不越过行尾。[四种字符宽度](../probes/rfc_audit.py#L214)均保留末尾完整命中，截断标记和末页断言通过。
4. **命名空间描述。** [宿主标签](../src/codemode/catalog.zig#L33)按命名空间去重，MCP 读取服务器配置中的 description。单行上限为 512 个 UTF-8 字节。[变更测试](../probes/rfc_audit.py#L352)核对描述增删、冲突拒绝、内部工具变化、声明差量和顶层工具可见性。[跨重启分页](../probes/rfc_audit.py#L389)核对旧脚本的顺序和签名保持不变，新脚本能查到新增工具和修改后的签名。
5. **历史检索与过期。** [真实换段测试](../src/storage/tests.zig#L198)通过内置 grep 搜索首段。[回收测试](../src/storage/tests.zig#L1082)通过内置 read 核对正文和诊断。原生宿主先尝试打开文件。文件缺失且存在[回收记录](../src/native/attachments.zig#L14)时返回 `OutputExpired`，意外删除和普通路径缺失返回 `FileNotFound`。空标记随输出目录保留，重新发布同名内容时清除。自定义文件系统自行提供过期诊断。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、两类日志同时追加后掉电、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** [A→B→A 对照](../probes/rfc_audit.py#L314)保持配对且 B 未收到测试标记。但首次[组装工具调用](../src/model/stream.zig#L222)已经没有签名。不能据此认定兼容目标可取回原始续传材料。实际输出上限在[协议编码](../src/model/provider.zig#L283)按模型能力计算，[Thread 绑定](../src/model.zig#L36)没有独立的模型输出容量。需要用同一请求验证改配置、重启和原样重试的最终 HTTP 字节。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 高级驱动与裸 step 各有测试，但尚未逐事件对照同一输入下的提交、受理、模型请求及副作用计数。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。
- **七条完全未验证。** 三种 Provider 传输的等价用量与准入，大小写别名并发建文件，无超时执行超过十分钟，自然退出与取消竞争，显式 cwd 后再省略，末段恰满 8 MiB 后只改配置再追加两行，百步长轮次只留最后十步的恢复与分叉。其余 129 条部分证据的缺项见矩阵最后一列。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 本地构建 | 格式、工作流静态检查及 ReleaseSafe 安装通过。Debug、ReleaseSafe 各 235 项通过 |
| WASI 与 QuickJS-ng | 137 项通过，44 项跳过。独立 QuickJS-ng 原生和 WASI 探针退出时活跃分配均为 0 |
| 嵌入与回归 | Zig、C、Node WASI 的 17 条执行轨迹一致。两种 C 宿主的 62 项嵌入测试及 20 组 RFC 探针输出各自一致。grep 用例共用原生工具进程。浏览器回放核对 596 帧、31 个实例、12 次恢复及 12 个旧回复 |
| 原生宿主 | CLI、PTY、MCP、84 项配置对照、OAuth 轮换及自定义凭据存储通过。传输和签发使用本地模拟服务 |
| 真实模型 | OpenRouter 上的 DeepSeek V4.1 Flash 1214 通过 native、responses、snapshot、completions、code、compact 六组测试。snapshot 首次 TLS 初始化失败，独立重跑通过。Messages 仅验证本地模拟服务 |
| 长窗口 | 320 轮共 84,016,198 字节、11 段。三次恢复均读入 262,796 字节、5 行，耗时 5,616、1,926、2,059 微秒。十万条旧记录场景读入 514 字节、4 行。读入量指活动历史正文 |
| 验证范围 | 本轮修复在 macOS arm64 和本地 WASI 验证。远端 CI 对应已推送的审计基准，不包含这些修复 |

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

[RFC 回归探针](../probes/rfc_audit.py)已加入常规 CI，预期 20 组通过，退出码为 0。真实模型测试会产生 API 费用，见 [README](../README.md#models-and-http)。
