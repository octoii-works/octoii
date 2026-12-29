# Octoii 全量 RFC 验收审计

2026-12-29 · 基准 [4f6eef3b](https://github.com/octoii-works/octoii/commit/4f6eef3b7a97fef81baa639856eb36f6d3734073) · `refactor/kernel` · macOS arm64 · Zig 0.17.1

**RFC-0002 的 30 条显式场景已逐项验证。** 本轮新增 14 条完整证据。[逐项矩阵](ACCEPTANCE-MATRIX.md)共 259 条，196 条已验证，63 条部分覆盖。完整验收仍待补证。

[上一轮报告](https://github.com/octoii-works/octoii/blob/4f6eef3b7a97fef81baa639856eb36f6d3734073/docs/ACCEPTANCE.md)保留钩子、外部调用和取消恢复验证记录。

## 验收口径

逐条比对 RFC-0000 的三个贯穿步骤、十一项跨模块场景及 RFC-0001 至 0006 的验收段落。跨文档重复场景分别计数。每行链接原文、实现或测试。已验证要求有运行断言或等价组合证据。部分表示只验证了子条件，仍缺指定的组合、故障时点、次数或宿主对照。偏差要求有相反行为或明确缺少所需能力。未验证表示尚无该场景的有效运行证据。正文约束单独审查，不把代码存在、交叉编译或旧版探针视作验收通过。

| RFC | 已验证 | 部分 | 偏差 | 未验证 | 合计 |
|---|---:|---:|---:|---:|---:|
| [0000](ACCEPTANCE-MATRIX.md#rfc-0000) | 13 | 1 | 0 | 0 | 14 |
| [0001](ACCEPTANCE-MATRIX.md#rfc-0001) | 18 | 1 | 0 | 0 | 19 |
| [0002](ACCEPTANCE-MATRIX.md#rfc-0002) | 30 | 0 | 0 | 0 | 30 |
| [0003](ACCEPTANCE-MATRIX.md#rfc-0003) | 59 | 25 | 0 | 0 | 84 |
| [0004](ACCEPTANCE-MATRIX.md#rfc-0004) | 37 | 6 | 0 | 0 | 43 |
| [0005](ACCEPTANCE-MATRIX.md#rfc-0005) | 19 | 12 | 0 | 0 | 31 |
| [0006](ACCEPTANCE-MATRIX.md#rfc-0006) | 20 | 18 | 0 | 0 | 38 |
| 全部 | 196 | 63 | 0 | 0 | 259 |

## 本轮复验

1. **来源隔离。** [A→B→A](../probes/rfc_audit.py#L323)使用固定的外部 Provider 签名和不透明字段。此前首次组装消息时会丢失这些字段。现在按来源、提供方和模型三者匹配，保留原始历史，在预算计算前排除其他目标无权使用的数据。小窗口同时测试私有字段过滤与超长工具文本裁剪。普通事件和摘要均排除专属字段。持久化宿主能接触原始历史，仍需妥善保管。
2. **流和工具配对。** [分片对照](../src/model/tests.zig#L372)覆盖 UTF-8 跨字节和跨事件边界。[内存 Provider 与三种协议](../probes/kernel.zig#L2850)覆盖缺失及重复调用 ID、逆序返回和新指导，核对内部身份及后续请求体。[Messages 终态](../probes/kernel.zig#L2938)在完整成功前不放行任何钩子或工具。
3. **重试与计量。** [本地 HTTP 服务](../probes/messages_retry.py)在工具块结束后分别断流、报错、截断或完成。只有最后一种情况执行了一次 Shell。断流后在退避期终止 CLI，更换端点时恢复被拒绝。恢复原端点并切换默认模型后，重试与初始 HTTP 请求体逐字节一致，max_tokens 保持 2048，新一轮使用 4096。核对两次尝试的输入、输出、缓存读写合计。另用 [10、20、20 累计值](../src/model/tests.zig#L397)验证单次计量。
4. **模型能力。** [SDK](../probes/kernel.zig#L2830)将模型容量与单次上限分开，在初始化和切换时验证。已声明推理能力的 Responses、Completions 可显式关闭推理。Messages 当前不支持显式推理等级，传入任何等级会报错。[同一提供方下的模型](../src/model/tests.zig#L458)分别验证窗口、输出容量及图片输入。`octoii --list-providers` 可在没有配置时离线列出连接预设。

## 正文边界和待补证据

- **Thread 与持久化。** 丢失终态确认、旧回执排队、取消 Shell 后两次重启、配置连续提交已有新增断言。仍需注入真实 CLI 核实失败、磁盘写满及过期写者延迟提交。恢复测试中的模拟进程退出不等同于物理断电。
- **Provider 与上下文。** 签名隔离使用外部 Provider 的规范化响应。内置 HTTP 适配器没有承诺转发任意厂商字段。仍需覆盖长轮次混合并行和脚本调用、多块压缩途中取消或切换绑定等场景。
- **执行环境。** 已验证原生句柄换名后仍读取原对象，悬空链接、跨链接父目录、UTF-8 分页和不同 cwd 共享文件系统的独立取消。仍缺完整的双向异构宿主测试。真实访问必须保留链接后的父目录语义，不能只检查字符串拼接。
- **宿主与交互。** 驱动对照使用固定脚本，仍需跨 Zig、C 和 Wasm 核对压缩后多步恢复的事件与窗口。还需补齐断开的 stdout、旧连接迟到目录更新、交互式 URL 导航和跨会话路由。浏览器回放与本地 HTTPS 签发服务没有验证第三方账号登录。

## 本轮执行记录

| 验证面 | 结果 |
|---|---|
| 原生测试 | Debug 和 ReleaseSafe 各 262 项通过，含 184 项内核、68 项消费端及 10 项 CLI 测试 |
| 本地 HTTP | Messages 的断流、报错、截断和成功四组通过。测试仅使用临时目录和回环服务 |
| 嵌入与宿主 | WASI 通过 147 项、跳过 50 项。Zig、C、WASI 的 17 条执行轨迹一致。两种 C 宿主的 62 项嵌入验收、22 组 RFC 探针和 16 组恢复测试输出一致。CLI、84 项配置对照和 OAuth 回归通过 |
| 实际模型 | 通过 OpenRouter 使用 DeepSeek V4.1 Flash 1214，native、responses、snapshot、completions、code、compact 六组通过。Anthropic Messages 使用本地模拟服务 |
| 范围 | [远端 CI](https://github.com/octoii-works/octoii/actions/runs/52528177122)对应上轮提交，本轮修复在本机复验 |

## 复现

在仓库根目录运行。冷启动探针使用本地 stdio MCP 测试服务，无需外部账号。跨平台嵌入对照和其他宿主测试详见 [CI 工作流](../.github/workflows/ci.yml)。

```sh
zig fmt --check build.zig src probes/kernel.zig
zig build test --summary all
zig build test -Doptimize=ReleaseSafe --summary all
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
python3 probes/messages_retry.py
python3 probes/cli.py
zig build embed
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/c-host
python3 probes/rfc_audit.py zig-out/bin/octoii-c-probe
python3 probes/acceptance.py zig-out/bin/c-host
python3 probes/hook_recovery.py zig-out/bin/c-host
python3 probes/hook_recovery.py zig-out/bin/octoii-c-probe
```
