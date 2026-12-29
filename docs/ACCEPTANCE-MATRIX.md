# 逐项验收矩阵

审计对象为 `b889bc7d`。本表保留基线结果，后续修复及新测试见[工具停用与原生流复验](ACCEPTANCE.md#第四轮工具停用与原生流复验)、[配置、模型流与历史复验](ACCEPTANCE.md#第三轮配置模型流与历史复验)、[宿主复验](ACCEPTANCE.md#第二轮宿主复验)和[首轮复验](ACCEPTANCE.md#首轮修复复验)。判据、复现方法及优先级见[验收报告](ACCEPTANCE.md)。每行对应一条原文，编号链接到 RFC。证据列链接到测试或相关实现，单有实现不表示已验证。新增探针属于本次审计，未计入基线测试数。

## RFC-0000

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L92](rfcs/0000-architecture.md#L92) | 直接与脚本编辑 | 已验证 | [embed.mjs L148](../probes/embed.mjs#L148) | 三端直接与脚本参数及完整输出一致 |
| [L93](rfcs/0000-architecture.md#L93) | 中断后继续原编辑 | 已验证 | [embed.mjs L234](../probes/embed.mjs#L234) | 两条路径都在编辑钩子前重启并复用 Ticket |
| [L94](rfcs/0000-architecture.md#L94) | 目标消失、歧义、无关行变化 | 已验证 | [embed.mjs L265](../probes/embed.mjs#L265) | 四组文件断言通过，未跑命令的说明来自固定回复 |
| [L102](rfcs/0000-architecture.md#L102) | 无 Store 的虚拟工作区，首次对话后进入子目录 | 部分 | [kernel.zig L577](../probes/kernel.zig#L577) · [kernel.zig L631](../probes/kernel.zig#L631) | 子树发现、增量注入已测，缺跨轮进目录和无额外记录的联合断言 |
| [L103](rfcs/0000-architecture.md#L103) | 输入回执不在内存，查询期间收到相同 RequestId | 偏差 | [acceptance.py L183](../probes/acceptance.py#L183) | 查询失败没有对应的 loaded 结果，不能以 storage 拒绝并解除等待 |
| [L104](rfcs/0000-architecture.md#L104) | 工具批次 A、B 执行时收到指导，B 的结果先提交后重启 | 已验证 | [kernel.zig L1325](../probes/kernel.zig#L1325) | 已提交 B、补 A，指导和声明顺序均核对 |
| [L105](rfcs/0000-architecture.md#L105) | 脚本子调用改参后执行，宿主再转换程序值 | 部分 | [kernel.zig L936](../probes/kernel.zig#L936) · [kernel.zig L257](../probes/kernel.zig#L257) | 分别验证改参和转换，未同时验证恢复后的程序值 |
| [L106](rfcs/0000-architecture.md#L106) | 工具真实结果落盘后、输出转换前退出 | 已验证 | [kernel.zig L366](../probes/kernel.zig#L366) | 仅恢复转换，写入计数未增加 |
| [L107](rfcs/0000-architecture.md#L107) | 工具钩子恢复后，原工具暂时离线，随后被明确停用 | 偏差 | [kernel.zig L1147](../probes/kernel.zig#L1147) · [thread/script.zig L201](../src/thread/script.zig#L201) | 目录撤销有效，暂离线与永久停用没有独立的等待路径 |
| [L108](rfcs/0000-architecture.md#L108) | 独立压缩期间提交 A、B，A 的回执丢失后重启 | 部分 | [storage/tests.zig L577](../src/storage/tests.zig#L577) · [thread/tests.zig L357](../src/thread/tests.zig#L357) | 有摘要中接收和重启用例，缺首条受理确认丢失的组合 |
| [L109](rfcs/0000-architecture.md#L109) | 压缩后修改配置、重启、发起首次对话请求 | 部分 | [storage/tests.zig L788](../src/storage/tests.zig#L788) · [kernel.zig L731](../probes/kernel.zig#L731) | 已有偏好恢复和基线重建，未串起切换后立即重试 |
| [L110](rfcs/0000-architecture.md#L110) | 压缩中追加指导并切换到更小的模型 | 偏差 | [acceptance.py L192](../probes/acceptance.py#L192) | 相关配置切换后旧摘要仍写入历史 |
| [L111](rfcs/0000-architecture.md#L111) | 提交确认丢失时 CLI 必须退出 | 部分 | [storage/tests.zig L74](../src/storage/tests.zig#L74) · [native/driver.zig L270](../src/native/driver.zig#L270) | 驱动会核实未知提交，未对真实 CLI 注入核实失败 |
| [L112](rfcs/0000-architecture.md#L112) | 取消前 Shell 已派发，恢复时无可靠回执 | 部分 | [kernel.zig L510](../probes/kernel.zig#L510) · [storage/tests.zig L162](../src/storage/tests.zig#L162) | 已测在途 Shell 和取消意图，缺同一次 Shell 取消重启 |

## RFC-0001

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L219](rfcs/0001-thread.md#L219) | 流式输出最后一个分片之后、结束判定之前追加输入，仍在本 Turn 处理一次 | 已验证 | [thread/tests.zig L86](../src/thread/tests.zig#L86) | 尾分片后指导只注入一次 |
| [L220](rfcs/0001-thread.md#L220) | 同一事件序列在内存宿主下两次运行，得到同序的 CallId、参数及终态 | 部分 | [embed.mjs L148](../probes/embed.mjs#L148) | 三宿主轨迹一致，缺同一内存宿主两次捕获后的精确对照 |
| [L221](rfcs/0001-thread.md#L221) | 取消 A 后启动 B，再收到 A 的结果或取消请求，B 保持不变 | 已验证 | [acceptance.py L119](../probes/acceptance.py#L119) | 旧钩子回执和旧取消都不影响 B |
| [L222](rfcs/0001-thread.md#L222) | 改参沿用同一 Ticket | 部分 | [acceptance.py L221](../probes/acceptance.py#L221) · [kernel.zig L936](../probes/kernel.zig#L936) | 直接钩子阶段和 Ticket 已测，缺父子互换回执 |
| [L223](rfcs/0001-thread.md#L223) | 工具停用与前置钩子交错时，旧回执不能触发已经停用的工具 | 已验证 | [kernel.zig L1147](../probes/kernel.zig#L1147) | 子工具撤销后原回执不能触发派发 |
| [L224](rfcs/0001-thread.md#L224) | 输入回执丢失并跨压缩重启，使用相同 RequestId 重发得到原 Receipt，内容变化时报冲突 | 已验证 | [storage/tests.zig L490](../src/storage/tests.zig#L490) | 重启后旧键相同内容命中，不同内容冲突 |
| [L225](rfcs/0001-thread.md#L225) | 首次发现尚未完成时不返回受理成功 | 部分 | [kernel.zig L660](../probes/kernel.zig#L660) · [thread/tests.zig L37](../src/thread/tests.zig#L37) | 发现等待和重复回执分别覆盖，缺发现次数断言 |
| [L226](rfcs/0001-thread.md#L226) | 同键异内容和回执查询失败各返回一次 input_rejected | 偏差 | [acceptance.py L183](../probes/acceptance.py#L183) · [storage/tests.zig L48](../src/storage/tests.zig#L48) | 未知提交有核实流程，查询失败没有受理失败回送 |
| [L227](rfcs/0001-thread.md#L227) | 独立压缩退避期间受理第一条新输入，分块或重试后用首次 CallId 取消压缩 | 偏差 | [acceptance.py L189](../probes/acceptance.py#L189) | 普通网络错误直接结束独立摘要，没有可取消的退避窗口 |
| [L228](rfcs/0001-thread.md#L228) | 结束提交尚未确认时到达新输入，确认后只创建一个新 Turn | 部分 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [kernel.zig L121](../probes/kernel.zig#L121) | 提交重投和重复确认已测，缺末次提交挂起时的新任务排队 |
| [L229](rfcs/0001-thread.md#L229) | 模型请求进行中受理指导，工具结果写入历史后注入 | 部分 | [kernel.zig L552](../probes/kernel.zig#L552) · [kernel.zig L1325](../probes/kernel.zig#L1325) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 序列和分叉分别覆盖，未做一次完整跨工具重启分叉 |
| [L230](rfcs/0001-thread.md#L230) | 压缩期间追加两条指导，下一次请求按顺序各包含一次 | 部分 | [thread/tests.zig L357](../src/thread/tests.zig#L357) · [thread/tests.zig L257](../src/thread/tests.zig#L257) | 分别覆盖摘要输入和原样重试，未验证两条指导贯穿两者 |
| [L231](rfcs/0001-thread.md#L231) | 两个读取逆序完成，分别在第一个结果提交前后重启 | 部分 | [kernel.zig L1325](../probes/kernel.zig#L1325) · [kernel.zig L1386](../probes/kernel.zig#L1386) · [kernel.zig L1574](../probes/kernel.zig#L1574) | 已测完成项发布后恢复，缺发布前同一中断点 |
| [L232](rfcs/0001-thread.md#L232) | 外部调用已生效但回执丢失时取消并重启 | 部分 | [kernel.zig L910](../probes/kernel.zig#L910) · [storage/tests.zig L162](../src/storage/tests.zig#L162) · [kernel.zig L434](../probes/kernel.zig#L434) | 不明副作用、取消及迟到处理分开验证 |
| [L233](rfcs/0001-thread.md#L233) | 在构建候选状态和 Output 切片的各分配点注入失败，验证上一状态仍可用，宿主未收到部分事件或动作 | 部分 | [thread/tests.zig L189](../src/thread/tests.zig#L189) · [thread/tests.zig L194](../src/thread/tests.zig#L194) · [storage/tests.zig L329](../src/storage/tests.zig#L329) · [embedding.zig L181](../src/embedding.zig#L181) | 正常、取消、持久化和编码路径有故障注入，未覆盖所有脚本与并行变更点 |
| [L234](rfcs/0001-thread.md#L234) | 同一提交先报告未知、再核实成功并收到迟到确认，只有一次 committed，且先于依赖它的终态和动作 | 已验证 | [kernel.zig L121](../probes/kernel.zig#L121) · [storage/tests.zig L74](../src/storage/tests.zig#L74) | 未知结果先核实，再发布终态，重复回执不推进 |
| [L235](rfcs/0001-thread.md#L235) | 仅改变 Execution 或配置的提交产生空 entries 通知 | 部分 | [storage/tests.zig L788](../src/storage/tests.zig#L788) · [storage/tests.zig L197](../src/storage/tests.zig#L197) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 独立状态提交、换段、压缩均有用例，缺跨三个边界的统一计费断言 |
| [L236](rfcs/0001-thread.md#L236) | 流式增量可只产生 Event | 部分 | [thread/tests.zig L63](../src/thread/tests.zig#L63) · [embed.mjs L148](../probes/embed.mjs#L148) | 增量和混合顺序已测，缺订阅者重入测试 |
| [L237](rfcs/0001-thread.md#L237) | 同一 prompt 的提交确认重复到达时只发一次 input_accepted | 已验证 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [thread/tests.zig L37](../src/thread/tests.zig#L37) · [kernel.zig L121](../probes/kernel.zig#L121) | 重复确认与显式重投的不同语义已覆盖 |

## RFC-0002

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L216](rfcs/0002-model.md#L216) | 逐字节切分包含中文的响应，再将多个事件合并投递 | 部分 | [model/tests.zig L59](../src/model/tests.zig#L59) | 按字节拆分中文已测，未与任意合并分帧的结果逐块对照 |
| [L217](rfcs/0002-model.md#L217) | 同一消息的两个文本块与另一位置的参数增量交错 | 已验证 | [model/tests.zig L59](../src/model/tests.zig#L59) | 两个文本块及交错参数按位置收束 |
| [L218](rfcs/0002-model.md#L218) | 两次调用缺失或共用供应商 ID，后一个先完成 | 部分 | [model/tests.zig L17](../src/model/tests.zig#L17) · [model/tests.zig L59](../src/model/tests.zig#L59) · [kernel.zig L1386](../probes/kernel.zig#L1386) | 缺供应商 ID 的处理和逆序结果分别覆盖，未复现共用 ID 的整链 |
| [L219](rfcs/0002-model.md#L219) | 已收到参数完成和 Item 完成，随后断流或报告截断 | 已验证 | [model/tests.zig L59](../src/model/tests.zig#L59) · [thread/tests.zig L146](../src/thread/tests.zig#L146) | 缺终态或不完整快照未进入工具派发 |
| [L220](rfcs/0002-model.md#L220) | 未开始的增量、冲突快照或超限位置 | 已验证 | [model/tests.zig L59](../src/model/tests.zig#L59) · [thread/tests.zig L146](../src/thread/tests.zig#L146) · [thread/tests.zig L234](../src/thread/tests.zig#L234) | 顺序错误、快照冲突和有界状态机 |
| [L221](rfcs/0002-model.md#L221) | 第一次尝试断流，重试中收到旧终态；新终态重复投递 | 部分 | [thread/tests.zig L257](../src/thread/tests.zig#L257) · [thread/tests.zig L146](../src/thread/tests.zig#L146) | 已测退避与异常流，缺断流重试后重复有效工具终态的组合 |
| [L222](rfcs/0002-model.md#L222) | 响应已提交，首个工具尚未执行时重启 | 已验证 | [embed.mjs L234](../probes/embed.mjs#L234) · [kernel.zig L366](../probes/kernel.zig#L366) | 重启恢复工具 Ticket，未再次生成整批 |
| [L223](rfcs/0002-model.md#L223) | A 调用工具后切换 B 再回到 A | 部分 | [model/tests.zig L17](../src/model/tests.zig#L17) · [thread/tests.zig L512](../src/thread/tests.zig#L512) | 过滤私有值及换模型已测，签名随来源兼容回传未验证 |
| [L224](rfcs/0002-model.md#L224) | reasoning 缺省、off 和不支持的等级 | 部分 | [model/provider.zig L143](../src/model/provider.zig#L143) · [host/config.zig L254](../src/host/config.zig#L254) | 有 off 和能力检查，缺三种协议逐级能力对照 |
| [L225](rfcs/0002-model.md#L225) | SDK 请求上限高于已知模型上限 | 部分 | [context.zig L205](../src/context.zig#L205) · [model/provider.zig L269](../src/model/provider.zig#L269) | 适配层做能力检查，未验证 SDK 超过 M 在模型 Effect 前被拒绝 |
| [L226](rfcs/0002-model.md#L226) | SDK 指定 maxOutputTokens 后修改配置并恢复 | 部分 | [storage/tests.zig L438](../src/storage/tests.zig#L438) · [thread/tests.zig L512](../src/thread/tests.zig#L512) | 显式选项冻结有证据，未验证配置文件改动与服务端上限联动 |
| [L227](rfcs/0002-model.md#L227) | 压缩后首次对话请求前更换工具集，保留区间内仍有旧 system 差量 | 部分 | [kernel.zig L731](../probes/kernel.zig#L731) · [kernel.zig L1098](../probes/kernel.zig#L1098) | 声明重建与目录变化分开测试 |
| [L228](rfcs/0002-model.md#L228) | 基线随请求发布后、模型派发前中断 | 部分 | [storage/tests.zig L74](../src/storage/tests.zig#L74) · [storage/tests.zig L438](../src/storage/tests.zig#L438) | 有恢复和快照验证，缺中断在派发前时对系统记录条数的断言 |
| [L229](rfcs/0002-model.md#L229) | 在请求中途修改模型，随后发生原样重试 | 已验证 | [thread/tests.zig L512](../src/thread/tests.zig#L512) · [thread/tests.zig L257](../src/thread/tests.zig#L257) | 退避期间选择新模型，原重试沿用旧模型 |
| [L230](rfcs/0002-model.md#L230) | 完整输入 10000，缓存读 8000、写 0，输出 1500 含推理 500 | 已验证 | [model/tests.zig L152](../src/model/tests.zig#L152) · [context.zig L205](../src/context.zig#L205) · [native/http.zig L71](../src/native/http.zig#L71) | 缓存扣除、四项合计及 0.022 USD 向量 |
| [L231](rfcs/0002-model.md#L231) | 同一用量实报 0 USD，或无实报且缺缓存读单价 | 部分 | [model/tests.zig L152](../src/model/tests.zig#L152) · [model.zig L94](../src/model.zig#L94) | 实报零值通过，缺缓存单价时未单独执行 |
| [L232](rfcs/0002-model.md#L232) | 连续临时失败，使用默认策略 | 已验证 | [model/tests.zig L152](../src/model/tests.zig#L152) · [thread/tests.zig L257](../src/thread/tests.zig#L257) | 五次默认延迟和停止条件 |
| [L233](rfcs/0002-model.md#L233) | 首次限流分别要求等待 10 秒和 61 秒 | 已验证 | [model/tests.zig L152](../src/model/tests.zig#L152) | 十秒与六十一秒边界 |
| [L234](rfcs/0002-model.md#L234) | 429 表示配额耗尽，或 SDK 将 maxRetries 设为 0 后断流 | 部分 | [model/tests.zig L152](../src/model/tests.zig#L152) | 配额错误不重试，缺 maxRetries 为零的断流用例 |
| [L235](rfcs/0002-model.md#L235) | 首次尝试失败后同一 CallId 重试成功 | 部分 | [storage/tests.zig L393](../src/storage/tests.zig#L393) · [thread/tests.zig L257](../src/thread/tests.zig#L257) | 有报告时失败与成功按次计量，无报告分支见审计发现 |
| [L236](rfcs/0002-model.md#L236) | 收到累计用量 10、20 和最终值 20 | 部分 | [model.zig L65](../src/model.zig#L65) · [model/tests.zig L108](../src/model/tests.zig#L108) | 采用累计字段覆盖，有流式更新用例，缺 10、20、20 向量 |
| [L237](rfcs/0002-model.md#L237) | messages 同批两个 tool_use，结果逆序返回且有新指导 | 部分 | [model/tests.zig L17](../src/model/tests.zig#L17) · [kernel.zig L1325](../probes/kernel.zig#L1325) | 单调用投影和批次逆序分别验证，缺 Messages 双调用带指导 |
| [L238](rfcs/0002-model.md#L238) | messages 参数跨多个 SSE 事件，块完成后断流、报错或 max_tokens 截断 | 部分 | [model/tests.zig L108](../src/model/tests.zig#L108) · [embed.mjs L148](../probes/embed.mjs#L148) | 已覆盖分片、断流、截断和完整终态，缺 Messages 报错后派发计数 |
| [L239](rfcs/0002-model.md#L239) | messages 缺省输出上限并在重试前更改配置 | 部分 | [context.zig L205](../src/context.zig#L205) · [native/http.zig L39](../src/native/http.zig#L39) | 缺省预算和来源绑定有实现，修改配置后可能直接拒绝恢复，未验证原值重试 |
| [L240](rfcs/0002-model.md#L240) | 内存 Provider 与内置协议返回等价的固定响应 | 部分 | [model/tests.zig L271](../src/model/tests.zig#L271) · [kernel.zig L220](../probes/kernel.zig#L220) | 协议快照对齐，缺自定义 Provider 同输入对照 |
| [L241](rfcs/0002-model.md#L241) | 同一 Provider 下两个模型的窗口与模态不同 | 部分 | [host/config.zig L254](../src/host/config.zig#L254) · [cli.py L509](../probes/cli.py#L509) | 独立模型能力及摘要端点有例，兄弟模型间模态隔离未完整断言 |
| [L242](rfcs/0002-model.md#L242) | 同名服务更换端点后恢复请求 | 部分 | [native/http.zig L39](../src/native/http.zig#L39) · [storage/tests.zig L365](../src/storage/tests.zig#L365) | 来源不同时拒绝恢复，缺同名 HTTP 端点替换时的外发计数 |
| [L243](rfcs/0002-model.md#L243) | 内置 HTTP、宿主替换传输和外部 Provider | 未验证 | [native/http.zig L51](../src/native/http.zig#L51) | 未跑三种传输的相同请求与用量对照 |
| [L244](rfcs/0002-model.md#L244) | 同一 Provider 下只有一个模型指定 completions | 已验证 | [model/tests.zig L255](../src/model/tests.zig#L255) · [host/config.zig L254](../src/host/config.zig#L254) | 协议覆盖与缺省选择 |
| [L245](rfcs/0002-model.md#L245) | 离线加载只有 Provider 预设的安装 | 部分 | [model/tests.zig L255](../src/model/tests.zig#L255) | 预设无模型且离线，CLI 未验证无模型时列出预设 |

## RFC-0003

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L662](rfcs/0003-tools.md#L662) | 只读 FileSystem，无 Shell | 部分 | [kernel.zig L498](../probes/kernel.zig#L498) | 只读工具面已测，未对脚本和发现逐项断言 |
| [L663](rfcs/0003-tools.md#L663) | 文件打开后改名，在原路径创建另一个文件 | 未验证 | [native/fs.zig L23](../src/native/fs.zig#L23) | 有独立文件句柄，缺打开后改名替换实测 |
| [L664](rfcs/0003-tools.md#L664) | 底层多次短读、跨块 UTF-8、末尾与越界偏移 | 部分 | [kernel.zig L467](../probes/kernel.zig#L467) · [env.zig L16](../src/env.zig#L16) | UTF-8 跨块已测，缺短读回调与越界组合 |
| [L665](rfcs/0003-tools.md#L665) | 空目录、大目录、重复使用名称缓冲区 | 未验证 | [native/fs.zig L34](../src/native/fs.zig#L34) | 未模拟重用目录名称缓冲及大目录 |
| [L666](rfcs/0003-tools.md#L666) | 符号链接指向文件、目录或缺失目标 | 未验证 | [native/fs.zig L56](../src/native/fs.zig#L56) | 末级 stat 不跟随，未跑三类链接 |
| [L667](rfcs/0003-tools.md#L667) | 文件与目录读取中取消、发生错误或提前达到预算 | 部分 | [kernel.zig L1424](../probes/kernel.zig#L1424) · [env.zig L66](../src/env.zig#L66) | 有取消和 defer，缺逐个 Reader 关闭计数 |
| [L668](rfcs/0003-tools.md#L668) | POSIX 宿主操作 Windows 目标，Windows 宿主操作 POSIX 目标 | 未验证 | [env.zig L103](../src/env.zig#L103) · [env/discovery.zig L101](../src/env/discovery.zig#L101) | 未在双向异构宿主执行盘符和 UNC 测试 |
| [L669](rfcs/0003-tools.md#L669) | 路径含 `~`、`$HOME` 或符号链接后的 `..` | 未验证 | [env.zig L103](../src/env.zig#L103) | 已检查展开代码，未实测链接后的父目录语义 |
| [L670](rfcs/0003-tools.md#L670) | 并发创建大小写别名，同时有普通 edit | 未验证 | [tools.zig L157](../src/tools.zig#L157) | 写锁依赖共享 mutex，未验证大小写别名并发创建 |
| [L671](rfcs/0003-tools.md#L671) | 两个 ExecutionEnv 使用同一文件系统的不同 cwd，经别名修改同一文件 | 未验证 | [tools.zig L157](../src/tools.zig#L157) · [env.zig L48](../src/env.zig#L48) | 缺跨 cwd 共享及不同文件系统互不阻塞的并发证据 |
| [L672](rfcs/0003-tools.md#L672) | 新文件位于缺失的多级目录 | 部分 | [native/fs.zig L60](../src/native/fs.zig#L60) · [kernel.zig L202](../probes/kernel.zig#L202) | 原生 write 会创建父目录，未专测多层祖先 |
| [L673](rfcs/0003-tools.md#L673) | read 遇到超限单行后还有正文 | 部分 | [kernel.zig L467](../probes/kernel.zig#L467) | 首行超长后能继续，未验证最后一行超长 |
| [L674](rfcs/0003-tools.md#L674) | grep、glob 提前达到字节上限 | 未验证 | [tools/search.zig L154](../src/tools/search.zig#L154) · [tools/search.zig L183](../src/tools/search.zig#L183) | 未跑字节上限先于条数上限的逐页并集 |
| [L675](rfcs/0003-tools.md#L675) | grep 返回超长匹配行且无后续结果 | 未验证 | [tools/search.zig L92](../src/tools/search.zig#L92) | 代码有 UTF-8 截片，缺超长单行匹配位置断言 |
| [L676](rfcs/0003-tools.md#L676) | 直接和脚本 edit 以不同顺序替换两处相邻原文 | 部分 | [kernel.zig L197](../probes/kernel.zig#L197) · [embed.mjs L265](../probes/embed.mjs#L265) | 多处替换与脚本编辑分别验证，缺相邻片段反序对照 |
| [L677](rfcs/0003-tools.md#L677) | UTF-8 BOM 与 CRLF 文件用 LF 匹配首段 | 已验证 | [kernel.zig L197](../probes/kernel.zig#L197) · [kernel.zig L202](../probes/kernel.zig#L202) | 同一向量验证 BOM、换行及末行 |
| [L678](rfcs/0003-tools.md#L678) | 同一批次分别编辑混合换行文件中的 LF 行和 CRLF 行 | 部分 | [kernel.zig L197](../probes/kernel.zig#L197) · [tools/edit.zig L50](../src/tools/edit.zig#L50) | 混合换行输入已测，缺两处同时插入多行 |
| [L679](rfcs/0003-tools.md#L679) | 两处候选仅换行风格不同，或 old 的缩进不符 | 部分 | [embed.mjs L265](../probes/embed.mjs#L265) · [tools/edit.zig L23](../src/tools/edit.zig#L23) | 已测多候选，缺只差换行与缩进的组合 |
| [L680](rfcs/0003-tools.md#L680) | 空数组、顶层 old/new、重复或重叠匹配、仅在替换后才能匹配 | 部分 | [kernel.zig L197](../probes/kernel.zig#L197) · [tools.zig L88](../src/tools.zig#L88) | 已测重叠原子失败，缺全组无效输入对照 |
| [L681](rfcs/0003-tools.md#L681) | 仅通过 grep 获取唯一目标片段，执行 edit 前其他行被修改 | 部分 | [embed.mjs L265](../probes/embed.mjs#L265) · [tools/edit.zig L24](../src/tools/edit.zig#L24) | 保留无关改动已测，未走仅 grep 的路径 |
| [L682](rfcs/0003-tools.md#L682) | write 使用相同路径先后写入两次 | 未验证 | [tools.zig L156](../src/tools.zig#L156) | 实现直接写入，未断言重复整文件覆盖 |
| [L683](rfcs/0003-tools.md#L683) | 基线不变，同一非空命名空间增加工具、改变 Schema 或调整注册顺序 | 部分 | [kernel.zig L1098](../probes/kernel.zig#L1098) · [codemode/catalog.zig L55](../src/codemode/catalog.zig#L55) | 目录冻结已测，未遍历同命名空间重排和约束变化 |
| [L684](rfcs/0003-tools.md#L684) | 新增命名空间、修改其描述或移除最后一个可见工具 | 偏差 | [codemode/catalog.zig L56](../src/codemode/catalog.zig#L56) · [kernel.zig L1166](../probes/kernel.zig#L1166) | 目录提示只有命名空间名称，无命名空间描述及其变更能力 |
| [L685](rfcs/0003-tools.md#L685) | 禁用 execute 或构造摘要请求 | 部分 | [model/tests.zig L308](../src/model/tests.zig#L308) · [thread.zig L217](../src/thread.zig#L217) | 摘要无工具声明，禁用 execute 后的提示区块未单测 |
| [L686](rfcs/0003-tools.md#L686) | 按完整名称查询，另有同名片段出现在其他描述中 | 已验证 | [acceptance.py L246](../probes/acceptance.py#L246) | 精确名称优先且包含路径、描述、签名，无工具派发 |
| [L687](rfcs/0003-tools.md#L687) | 按命名空间分页后重放，宿主已增加新工具 | 部分 | [kernel.zig L1166](../probes/kernel.zig#L1166) · [codemode/runtime.js L160](../src/codemode/runtime.js#L160) | 已验证重放冻结，缺跨页筛选 |
| [L688](rfcs/0003-tools.md#L688) | 两个 MCP 服务提供同一 URI，服务自身也有 read_resource 工具 | 部分 | [mcp/resources.zig L159](../src/mcp/resources.zig#L159) · [mcp/resources.zig L199](../src/mcp/resources.zig#L199) · [mcp.zig L1218](../src/mcp.zig#L1218) | 分服务资源路由已测，缺同名服务工具碰撞组合 |
| [L689](rfcs/0003-tools.md#L689) | 两个命名空间注册同名工具 | 部分 | [cli.py L646](../probes/cli.py#L646) · [kernel.zig L782](../probes/kernel.zig#L782) | 两个服务同名工具已调用，缺钩子及重放同时核对 |
| [L690](rfcs/0003-tools.md#L690) | 命名空间含连字符，工具原名含点 | 已验证 | [kernel.zig L1166](../probes/kernel.zig#L1166) | 含连字符与点的完整名称经括号调用并重放 |
| [L691](rfcs/0003-tools.md#L691) | 外部名称缺少命名空间或与内置入口冲突 | 已验证 | [kernel.zig L1011](../probes/kernel.zig#L1011) · [codemode/catalog.zig L25](../src/codemode/catalog.zig#L25) | 非法名称、重名、保留入口 |
| [L692](rfcs/0003-tools.md#L692) | 外部工具省略 executionMode 和 replay | 部分 | [tools.zig L8](../src/tools.zig#L8) · [kernel.zig L782](../probes/kernel.zig#L782) | 缺省值在类型中，未同时验证串行调度和中断 |
| [L693](rfcs/0003-tools.md#L693) | 前置钩子的 action 分别为 skip 和 failed | 已验证 | [acceptance.py L203](../probes/acceptance.py#L203) | 两个分支均无派发且诊断不同 |
| [L694](rfcs/0003-tools.md#L694) | 顶层直接调用外部工具或脚本递归 execute | 已验证 | [acceptance.py L269](../probes/acceptance.py#L269) · [acceptance.py L246](../probes/acceptance.py#L246) | 直接外部与递归脚本都失败，无子派发 |
| [L695](rfcs/0003-tools.md#L695) | 父 execute 已启动，子写入的前置钩子尚未返回，此时停用工具 | 部分 | [kernel.zig L1147](../probes/kernel.zig#L1147) | 已测撤销外部工具，未测内置写入运行中停用 |
| [L696](rfcs/0003-tools.md#L696) | 两个钩子均关闭，或只启用其中一个 | 部分 | [embed.mjs L228](../probes/embed.mjs#L228) · [kernel.zig L257](../probes/kernel.zig#L257) · [kernel.zig L552](../probes/kernel.zig#L552) | 有开关和双钩子，缺所有父子阶段组合 |
| [L697](rfcs/0003-tools.md#L697) | read 的 limit 为字符串，前置钩子修复为整数 | 已验证 | [acceptance.py L216](../probes/acceptance.py#L216) | 字符串数字修复后只派发一次，保留 Ticket |
| [L698](rfcs/0003-tools.md#L698) | 参数不是对象、超过资源上限或入口不可用 | 部分 | [thread/tests.zig L215](../src/thread/tests.zig#L215) · [tools.zig L373](../src/tools.zig#L373) · [thread/dispatch.zig L168](../src/thread/dispatch.zig#L168) | 非法形状有保护，未逐项断言无钩子 |
| [L699](rfcs/0003-tools.md#L699) | 前置钩子替换写入路径，新目录存在未见指令 | 已验证 | [kernel.zig L577](../probes/kernel.zig#L577) · [kernel.zig L936](../probes/kernel.zig#L936) | 改参后的最终路径触发发现，新指令阻止写入 |
| [L700](rfcs/0003-tools.md#L700) | 改参后仍有非法字段或尝试更换工具 | 部分 | [thread/dispatch.zig L210](../src/thread/dispatch.zig#L210) · [tools.zig L83](../src/tools.zig#L83) | 未知字段会拒绝，未逐项测试非法补丁及换名 |
| [L701](rfcs/0003-tools.md#L701) | 仅替换 structuredOutput，或仅替换 output | 部分 | [kernel.zig L257](../probes/kernel.zig#L257) · [thread/script.zig L34](../src/thread/script.zig#L34) | 已测转换，缺有声明和无声明的脚本值对照 |
| [L702](rfcs/0003-tools.md#L702) | 补丁省略 structuredOutput、显式置 null 或返回不合规值 | 部分 | [message.zig L212](../src/message.zig#L212) · [thread/dispatch.zig L264](../src/thread/dispatch.zig#L264) | 可区分 JSON null，未测结构化值三态贯穿脚本恢复 |
| [L703](rfcs/0003-tools.md#L703) | 后置转换失败或尝试修改 status、usage | 偏差 | [acceptance.py L138](../probes/acceptance.py#L138) · [tools.zig L212](../src/tools.zig#L212) · [thread/dispatch.zig L264](../src/thread/dispatch.zig#L264) | 没有转换失败回送分支，取消时还会回退到未转换内容 |
| [L704](rfcs/0003-tools.md#L704) | 读取 A 后等待编辑 B 的前置钩子，重启期间 A 改变且 B 的目标片段消失 | 部分 | [embed.mjs L234](../probes/embed.mjs#L234) | 验证不重读与目标消失，同文件场景，缺 A、B 两个独立文件 |
| [L705](rfcs/0003-tools.md#L705) | 参数相同的两次调用，第二次执行前重启 | 部分 | [kernel.zig L220](../probes/kernel.zig#L220) · [kernel.zig L836](../probes/kernel.zig#L836) | 有两次读取与脚本重启，缺同参数第二次调用前重启 |
| [L706](rfcs/0003-tools.md#L706) | 并行读取 B 已交付并提交，A 待决时重启 | 已验证 | [kernel.zig L836](../probes/kernel.zig#L836) · [codemode.zig L271](../src/codemode.zig#L271) | 已提交 B 先交付，重放后顺序和竞速结果保留 |
| [L707](rfcs/0003-tools.md#L707) | 交付读取结果的提交成功后、脚本处理该值前崩溃 | 已验证 | [kernel.zig L836](../probes/kernel.zig#L836) | B 的交付提交后直接销毁，恢复只重新派发 A |
| [L708](rfcs/0003-tools.md#L708) | 重放产生的调用数不同或绑定契约不兼容 | 已验证 | [kernel.zig L1023](../probes/kernel.zig#L1023) · [kernel.zig L1166](../probes/kernel.zig#L1166) | 真实脚本声明及契约漂移均阻止继续执行 |
| [L709](rfcs/0003-tools.md#L709) | 父结果与 Store 已提交但未返回模型时重启 | 部分 | [kernel.zig L836](../probes/kernel.zig#L836) · [kernel.zig L1248](../probes/kernel.zig#L1248) | 结果与 Store 原子核实，缺返回模型前冷启动的 VM 计数 |
| [L710](rfcs/0003-tools.md#L710) | execute 重放时遇到已提交意图但无结果的 write | 部分 | [kernel.zig L910](../probes/kernel.zig#L910) | 已测可捕获的未知副作用，未二次重启验证 |
| [L711](rfcs/0003-tools.md#L711) | 脚本捕获一次拒绝，随后正常返回 | 已验证 | [kernel.zig L910](../probes/kernel.zig#L910) | 已捕获拒绝并正常返回脚本结果 |
| [L712](rfcs/0003-tools.md#L712) | 图文交替、日志穿插并显式返回 | 部分 | [kernel.zig L1214](../probes/kernel.zig#L1214) · [kernel.zig L1294](../probes/kernel.zig#L1294) | 图文与日志分别验证，缺交错返回值和进度开关对照 |
| [L713](rfcs/0003-tools.md#L713) | 输出文本和图片后抛错 | 部分 | [kernel.zig L782](../probes/kernel.zig#L782) | 文本后抛错已测，缺图片和已执行副作用计数 |
| [L714](rfcs/0003-tools.md#L714) | 文本超限且完整文件保存失败 | 偏差 | [native/driver.zig L270](../src/native/driver.zig#L270) · [native/store.zig L350](../src/native/store.zig#L350) | 提交附件失败向上传播，未生成保留预览的降级结果 |
| [L715](rfcs/0003-tools.md#L715) | 同一脚本覆盖、删除、保存 null 并修改读取副本 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) | 固定键序、显式 null、删除及副本隔离 |
| [L716](rfcs/0003-tools.md#L716) | 超出容量后捕获错误，或脚本写入后未捕获异常 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) · [kernel.zig L782](../probes/kernel.zig#L782) | 捕获超限保留旧值，未捕获失败丢弃本轮写入 |
| [L717](rfcs/0003-tools.md#L717) | 脚本返回 null、undefined 或循环引用 | 已验证 | [acceptance.py L246](../probes/acceptance.py#L246) | null、undefined、循环对象三种返回 |
| [L718](rfcs/0003-tools.md#L718) | 直接与脚本调用省略 timeout，模拟运行超过 10 分钟 | 未验证 | [native/shell.zig L109](../src/native/shell.zig#L109) | 未模拟无超时超过十分钟 |
| [L719](rfcs/0003-tools.md#L719) | 指定 timeout，命令持续输出或提前关闭管道 | 部分 | [kernel.zig L408](../probes/kernel.zig#L408) · [native/shell.zig L103](../src/native/shell.zig#L103) | 有超时部分输出，未覆盖持续输出及提前关闭两种管道 |
| [L720](rfcs/0003-tools.md#L720) | argv 参数包含空格和通配符 | 已验证 | [kernel.zig L408](../probes/kernel.zig#L408) | argv 原样保留空格与通配符 |
| [L721](rfcs/0003-tools.md#L721) | 覆盖、删除、设空和关闭继承 | 部分 | [kernel.zig L408](../probes/kernel.zig#L408) · [native/shell.zig L48](../src/native/shell.zig#L48) | 已测关闭继承，缺覆盖、删除和空值组合 |
| [L722](rfcs/0003-tools.md#L722) | 远端超量输出，进度消费者阻塞 | 偏差 | [native/shell.zig L141](../src/native/shell.zig#L141) | 进度回调同步位于排空循环内，阻塞的消费者会阻塞后续读取 |
| [L723](rfcs/0003-tools.md#L723) | 日志写满或后代持有输出管道 | 部分 | [native/shell.zig L103](../src/native/shell.zig#L103) · [env/output.zig L78](../src/env/output.zig#L78) | 代码有文件上限和排空截止，未实测写满或后代占管道 |
| [L724](rfcs/0003-tools.md#L724) | 自然退出和取消竞争 | 未验证 | [native/shell.zig L98](../src/native/shell.zig#L98) | 缺自然退出与取消竞争的压力测试 |
| [L725](rfcs/0003-tools.md#L725) | 指定 cwd 后再省略 cwd | 未验证 | [native/shell.zig L72](../src/native/shell.zig#L72) | 未连续切换并省略 cwd 验证 |
| [L726](rfcs/0003-tools.md#L726) | shell 已派发，结果提交前终止实例 | 已验证 | [kernel.zig L510](../probes/kernel.zig#L510) | 已提交 Shell 意图不重复派发，按中断配对 |
| [L727](rfcs/0003-tools.md#L727) | 同名工具契约不兼容、参数漂移或重放 Blob 缺失 | 部分 | [kernel.zig L1023](../probes/kernel.zig#L1023) · [kernel.zig L1166](../probes/kernel.zig#L1166) · [storage/tests.zig L1050](../src/storage/tests.zig#L1050) | 参数和绑定漂移已测，附件缺失只验证了分叉 |
| [L728](rfcs/0003-tools.md#L728) | 脚本提前返回或等待永远无法完成的 Promise | 已验证 | [kernel.zig L970](../probes/kernel.zig#L970) · [codemode.zig L302](../src/codemode.zig#L302) | 脱离调用被取消，未决 Promise 不空转 |
| [L729](rfcs/0003-tools.md#L729) | 计算预算充足时连续等待 2000 个已解决的 Promise | 已验证 | [acceptance.py L246](../probes/acceptance.py#L246) | 2000 次已完成 Promise 同次返回，无 timer |
| [L730](rfcs/0003-tools.md#L730) | 主 Promise 永远待决且没有子调用 | 已验证 | [codemode.zig L302](../src/codemode.zig#L302) | 无法推进的 Promise 给出失败并释放 VM |
| [L731](rfcs/0003-tools.md#L731) | 100 个独立 read 并行提交 | 部分 | [kernel.zig L1063](../probes/kernel.zig#L1063) | 上限八个已测，缺 100 项完整重填与结果顺序 |
| [L732](rfcs/0003-tools.md#L732) | 长时间等待子调用后恢复 | 部分 | [kernel.zig L1098](../probes/kernel.zig#L1098) · [codemode.zig L79](../src/codemode.zig#L79) | 同一 VM 保持计算状态，缺长等待与跨重启剩余额度对照 |
| [L733](rfcs/0003-tools.md#L733) | 无限循环、微任务持续增长、内存耗尽或日志过量 | 部分 | [codemode.zig L302](../src/codemode.zig#L302) · [kernel.zig L1294](../probes/kernel.zig#L1294) | 同步和异步死循环、长日志已测，缺真实堆耗尽恢复 |
| [L734](rfcs/0003-tools.md#L734) | shell 非零退出且返回合规结构化值 | 部分 | [kernel.zig L408](../probes/kernel.zig#L408) · [thread/script.zig L34](../src/thread/script.zig#L34) | 原生退出码已测，未验证脚本消费非零结果 |
| [L735](rfcs/0003-tools.md#L735) | 外部定义与内置工具重名 | 已验证 | [kernel.zig L1011](../probes/kernel.zig#L1011) | 注册碰撞被拒绝 |
| [L736](rfcs/0003-tools.md#L736) | 同一内置工具经直接调用与脚本调用 | 部分 | [embed.mjs L148](../probes/embed.mjs#L148) · [kernel.zig L936](../probes/kernel.zig#L936) | 读改回读已对照，未逐个比较六个内置工具 |
| [L737](rfcs/0003-tools.md#L737) | 并发工具声明 unsafe，恢复时改为 safe | 部分 | [kernel.zig L1166](../probes/kernel.zig#L1166) | 覆盖 safe 改 unsafe，缺反向策略与并发组合 |
| [L738](rfcs/0003-tools.md#L738) | 默认值、必填可空值、越界整数和未知字段 | 偏差 | [acceptance.py L149](../probes/acceptance.py#L149) · [tools.zig L328](../src/tools.zig#L328) | read.limit 声明仅整数，但显式 null 被实际派发 |
| [L739](rfcs/0003-tools.md#L739) | Provider 简化了可见 Schema | 部分 | [tools.zig L76](../src/tools.zig#L76) · [acceptance.py L216](../probes/acceptance.py#L216) | Zig 最终校验独立，缺 Provider 简化后非法实参场景 |
| [L740](rfcs/0003-tools.md#L740) | 外部声明含组合约束、嵌套本地引用与递归分支 | 部分 | [codemode/runtime.js L127](../src/codemode/runtime.js#L127) · [codemode/catalog.zig L29](../src/codemode/catalog.zig#L29) | 已有局部引用及降级渲染，未验证嵌套递归、组合和零网络 |
| [L741](rfcs/0003-tools.md#L741) | 脚本传入字符串 "42" 和未声明字段，钩子修改其中一项 | 未验证 | [thread/script.zig L138](../src/thread/script.zig#L138) · [thread/dispatch.zig L210](../src/thread/dispatch.zig#L210) | 缺外部钩子保留其余字段类型的对照 |
| [L742](rfcs/0003-tools.md#L742) | 外部工具已成功执行但宿主报告输出不可用 | 部分 | [thread/script.zig L48](../src/thread/script.zig#L48) · [thread/dispatch.zig L251](../src/thread/dispatch.zig#L251) | 缺结构化值有拒绝路径，未重启核对状态和副作用数 |
| [L743](rfcs/0003-tools.md#L743) | 进度显示过文本，最终 output 为空 | 部分 | [kernel.zig L434](../probes/kernel.zig#L434) · [thread/script.zig L49](../src/thread/script.zig#L49) | 临时进度与最终结果分离，缺空输出程序值断言 |
| [L744](rfcs/0003-tools.md#L744) | 进度中断后恢复已派发的外部调用 | 部分 | [kernel.zig L910](../probes/kernel.zig#L910) · [kernel.zig L434](../probes/kernel.zig#L434) | 进度和不明外部副作用分别已测 |
| [L745](rfcs/0003-tools.md#L745) | 结果同时携带 Diff 和摘要 | 部分 | [host/tool_report.zig L312](../src/host/tool_report.zig#L312) · [model/tests.zig L17](../src/model/tests.zig#L17) | UI 预览和模型过滤分别覆盖，未同时断言同一结果 |

## RFC-0004

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L327](rfcs/0004-storage.md#L327) | 成功、失败、取消后分别模拟终态确认丢失 | 部分 | [kernel.zig L121](../probes/kernel.zig#L121) · [storage/tests.zig L74](../src/storage/tests.zig#L74) · [storage/tests.zig L162](../src/storage/tests.zig#L162) | 成功与取消有证据，失败终态丢确认未复现 |
| [L328](rfcs/0004-storage.md#L328) | 仅受理带附件的指导后重启并重投相同 RequestId | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [message.zig L125](../src/message.zig#L125) | 指导恢复和图文引用分开验证，缺带图指导重投 |
| [L329](rfcs/0004-storage.md#L329) | 指导已追加到文件，在 State 替换前后分别中断 | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [storage/tests.zig L577](../src/storage/tests.zig#L577) | 旧尾和新状态均有证据，未覆盖指导注入时全部边界 |
| [L330](rfcs/0004-storage.md#L330) | 取消后又完成一轮并压缩 | 偏差 | [main.zig L632](../src/main.zig#L632) · [storage/tests.zig L162](../src/storage/tests.zig#L162) | 未处理指导留在历史，CLI 只查当前窗口，缺按 ID 查询旧终态 |
| [L331](rfcs/0004-storage.md#L331) | 独立压缩中受理 A、B，摘要发布前后分别崩溃 | 已验证 | [storage/tests.zig L577](../src/storage/tests.zig#L577) | 摘要原子发布两侧均恢复原轮次及指导，不重发摘要 |
| [L332](rfcs/0004-storage.md#L332) | 独立压缩退避时重启两次 | 偏差 | [acceptance.py L189](../probes/acceptance.py#L189) · [thread.zig L354](../src/thread.zig#L354) | 摘要未实现普通退避，现有恢复不区分等待重试与已派发 |
| [L333](rfcs/0004-storage.md#L333) | 空闲时手动压缩失败且有用量 | 已验证 | [acceptance.py L238](../probes/acceptance.py#L238) | 只有 usage，累计 input 123，无 turn_end |
| [L334](rfcs/0004-storage.md#L334) | 摘要含换行、引号和代码片段 | 部分 | [storage/tests.zig L567](../src/storage/tests.zig#L567) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 行内换行和重载已测，缺引号及代码片段组合 |
| [L335](rfcs/0004-storage.md#L335) | 分块摘要成功后发布确认丢失 | 部分 | [storage/tests.zig L739](../src/storage/tests.zig#L739) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 分块中断与单摘要丢确认分别验证，缺全链计费 |
| [L336](rfcs/0004-storage.md#L336) | 同一轮追加指导后工具返回，随后压缩或分叉 | 部分 | [storage/tests.zig L490](../src/storage/tests.zig#L490) · [kernel.zig L1325](../probes/kernel.zig#L1325) | 位置、原键隔离与配对分别覆盖，未逐字段比对 |
| [L337](rfcs/0004-storage.md#L337) | 长轮次的起始消息已进入摘要，随后恢复并追加指导 | 部分 | [storage/tests.zig L705](../src/storage/tests.zig#L705) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 已有轮次内切点和旧回执，缺同轮跨段恢复联合场景 |
| [L338](rfcs/0004-storage.md#L338) | 时间戳相同或回拨 | 部分 | [history_window.py L16](../probes/history_window.py#L16) · [thread/recovery.zig L74](../src/thread/recovery.zig#L74) | 回拨样本可恢复，缺跨同时间戳的消息次序断言 |
| [L339](rfcs/0004-storage.md#L339) | 连续两次纯状态提交 | 部分 | [storage/tests.zig L788](../src/storage/tests.zig#L788) · [storage/tests.zig L48](../src/storage/tests.zig#L48) | 状态提交版本与旧回执各有测试，未连续重投两次 |
| [L340](rfcs/0004-storage.md#L340) | 两类日志均已追加但 State 未发布 | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [kernel.zig L1677](../probes/kernel.zig#L1677) | 两类未发布记录分开验证 |
| [L341](rfcs/0004-storage.md#L341) | Store 未变时连续提交 100 个子调用结果 | 部分 | [kernel.zig L836](../probes/kernel.zig#L836) · [codemode/log.zig L23](../src/codemode/log.zig#L23) | 按游标增量追加，未测连续 100 个结果的字节增长 |
| [L342](rfcs/0004-storage.md#L342) | 终态发布前后中断日志清理 | 部分 | [kernel.zig L1248](../probes/kernel.zig#L1248) · [kernel.zig L1677](../probes/kernel.zig#L1677) · [storage/tests.zig L1237](../src/storage/tests.zig#L1237) | 发布两侧分别有清理证据，缺同一会话的完整切点注入 |
| [L343](rfcs/0004-storage.md#L343) | 空闲、仅执行进度变化、普通两次提交 | 已验证 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [storage/tests.zig L788](../src/storage/tests.zig#L788) · [kernel.zig L121](../probes/kernel.zig#L121) | 空追加与终态清除均有恢复断言 |
| [L344](rfcs/0004-storage.md#L344) | 追加、同步、改名前后中断或写满 | 部分 | [storage/tests.zig L74](../src/storage/tests.zig#L74) · [storage/tests.zig L1132](../src/storage/tests.zig#L1132) · [storage/tests.zig L1177](../src/storage/tests.zig#L1177) | 覆盖历史写完和改名后，缺磁盘写满与逐个同步点故障 |
| [L345](rfcs/0004-storage.md#L345) | 相同位置、相同长度、不同字节 | 已验证 | [storage/tests.zig L224](../src/storage/tests.zig#L224) · [storage/tests.zig L284](../src/storage/tests.zig#L284) · [storage/tests.zig L1079](../src/storage/tests.zig#L1079) | 同长内容替换触发冲突，前段同样核对 |
| [L346](rfcs/0004-storage.md#L346) | 丢失确认、重复确认、旧写者延迟提交 | 部分 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [storage/tests.zig L74](../src/storage/tests.zig#L74) · [native/store.zig L104](../src/native/store.zig#L104) | 迟到确认和锁检查有证据，未复现失锁后旧写者延迟写入 |
| [L347](rfcs/0004-storage.md#L347) | 截断 UTF-8、非法完整行、未知版本、越界字段 | 部分 | [storage/tests.zig L249](../src/storage/tests.zig#L249) · [storage/tests.zig L262](../src/storage/tests.zig#L262) · [storage/tests.zig L284](../src/storage/tests.zig#L284) | 版本与损坏拒绝有证据，未做完整 UTF-8 截断矩阵 |
| [L348](rfcs/0004-storage.md#L348) | 写入前发现请求在途时重启，与 running 已确认后重启 | 部分 | [kernel.zig L366](../probes/kernel.zig#L366) · [kernel.zig L311](../probes/kernel.zig#L311) | 有钩子和 running 恢复，缺 write 路径检查中断前后对照 |
| [L349](rfcs/0004-storage.md#L349) | 前置钩子改参，running 确认后崩溃 | 部分 | [kernel.zig L257](../probes/kernel.zig#L257) · [kernel.zig L311](../probes/kernel.zig#L311) · [kernel.zig L936](../probes/kernel.zig#L936) | 改参和中断分测，未核对 safe 修改后的最终参数不重问 |
| [L350](rfcs/0004-storage.md#L350) | 后置转换前、最终值落盘后分别中断 | 部分 | [kernel.zig L366](../probes/kernel.zig#L366) · [kernel.zig L836](../probes/kernel.zig#L836) | 后置阶段与已交付脚本值分开覆盖 |
| [L351](rfcs/0004-storage.md#L351) | 脚本收到转换值后重启，宿主转换逻辑已变 | 未验证 | [codemode/log.zig L88](../src/codemode/log.zig#L88) | 已见重放已保存值的路径，缺变更转换逻辑和显式 null |
| [L352](rfcs/0004-storage.md#L352) | 逆序完成的安全读取、已确认写入、脚本交付中断 | 已验证 | [kernel.zig L1325](../probes/kernel.zig#L1325) · [kernel.zig L366](../probes/kernel.zig#L366) · [kernel.zig L836](../probes/kernel.zig#L836) | 已提交的并行结果、写入、脚本交付不再次执行 |
| [L353](rfcs/0004-storage.md#L353) | unsafe 意图确认后分别在派发前、外部生效后中断 | 部分 | [kernel.zig L311](../probes/kernel.zig#L311) · [kernel.zig L910](../probes/kernel.zig#L910) | 以已确认意图恢复，缺真实外部生效和派发前的双向对照 |
| [L354](rfcs/0004-storage.md#L354) | 恢复中任一重放策略为 unsafe、未声明或找不到原工具 | 部分 | [kernel.zig L910](../probes/kernel.zig#L910) · [kernel.zig L1166](../probes/kernel.zig#L1166) | 策略变动有测试，缺原工具消失与完成结果同时存在 |
| [L355](rfcs/0004-storage.md#L355) | 同一 safe 调用在相同进度连续中断五次 | 已验证 | [acceptance.py L150](../probes/acceptance.py#L150) | 前四次按原调用递增，第五次生成 restart_limit |
| [L356](rfcs/0004-storage.md#L356) | 两个容器共享同一 FileSystem.id 和 cwd，恢复时只有另一个容器 | 部分 | [tools.zig L318](../src/tools.zig#L318) · [storage/tests.zig L365](../src/storage/tests.zig#L365) | 绑定包含 Shell 名与目标，缺同目录不同容器命令测试 |
| [L357](rfcs/0004-storage.md#L357) | 空闲时分叉到不同 env | 部分 | [storage/tests.zig L490](../src/storage/tests.zig#L490) · [thread.zig L566](../src/thread.zig#L566) | 仅复制窗口，缺更换环境后父子并行发现 |
| [L358](rfcs/0004-storage.md#L358) | 取消未决 Shell 后重启两次 | 部分 | [kernel.zig L510](../probes/kernel.zig#L510) · [storage/tests.zig L162](../src/storage/tests.zig#L162) · [kernel.zig L1574](../probes/kernel.zig#L1574) | Shell 未重发，缺取消 Shell 连续两次重启 |
| [L359](rfcs/0004-storage.md#L359) | 工具成功结果的 Store 确认丢失 | 已验证 | [embed.mjs L194](../probes/embed.mjs#L194) · [kernel.zig L1248](../probes/kernel.zig#L1248) | 工具结果提交后丢确认，核对字节并复用 |
| [L360](rfcs/0004-storage.md#L360) | 物理换段时追加输入、确认丢失 | 部分 | [storage/tests.zig L197](../src/storage/tests.zig#L197) · [storage/tests.zig L1079](../src/storage/tests.zig#L1079) | 物理换段与分叉分段有测试，缺普通指导跨段丢确认 |
| [L361](rfcs/0004-storage.md#L361) | 十万条历史记录位于 from 之前 | 已验证 | [history_window.py L16](../probes/history_window.py#L16) | 十万条合成前缀，记录恢复用量和进程 RSS，移走首段复测 |
| [L362](rfcs/0004-storage.md#L362) | 末段恰好达到 8 MiB，随后仅改配置，再提交两行 | 未验证 | [native/store.zig L684](../src/native/store.zig#L684) | 未制造恰满 8 MiB 后仅更新配置的指定边界 |
| [L363](rfcs/0004-storage.md#L363) | 压缩发布未换段，随后普通追加触发换段 | 部分 | [storage/tests.zig L197](../src/storage/tests.zig#L197) · [storage/tests.zig L490](../src/storage/tests.zig#L490) · [storage/tests.zig L1079](../src/storage/tests.zig#L1079) | 跨段和压缩分别验证，缺工具调用与结果分居两段 |
| [L364](rfcs/0004-storage.md#L364) | from 在旧段末尾，压缩期间又受理新任务 | 部分 | [history_window.py L16](../probes/history_window.py#L16) · [storage/tests.zig L577](../src/storage/tests.zig#L577) | 旧段末尾切点和压缩期间新任务分别覆盖 |
| [L365](rfcs/0004-storage.md#L365) | 摘要指针指向其他类型、行中间或未提交区域 | 已验证 | [history_window.py L89](../probes/history_window.py#L89) | 非摘要行、行中、已发布尾后均报 Corrupt，原状态字节不变 |
| [L366](rfcs/0004-storage.md#L366) | 仅更新显式偏好后重启，重复确认同一提交 | 已验证 | [storage/tests.zig L788](../src/storage/tests.zig#L788) | 偏好提交丢确认后复核，重开无新增历史 |
| [L367](rfcs/0004-storage.md#L367) | 脚本成功后确认丢失，随后压缩、分叉并在子端删键 | 部分 | [kernel.zig L836](../probes/kernel.zig#L836) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 子端删键不影响父端，未在同一场景先完成压缩 |
| [L368](rfcs/0004-storage.md#L368) | 分叉后删除父 Thread | 已验证 | [cli.py L437](../probes/cli.py#L437) · [storage/tests.zig L1079](../src/storage/tests.zig#L1079) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 移走父目录后重载，验证副本、模型、Store、回执隔离 |
| [L369](rfcs/0004-storage.md#L369) | 复用大型结果和图片 | 部分 | [kernel.zig L1214](../probes/kernel.zig#L1214) · [storage/tests.zig L1050](../src/storage/tests.zig#L1050) · [kernel.zig L1248](../probes/kernel.zig#L1248) | 已测图片引用去重与损坏，未覆盖任意大型结果和恢复依赖 |

## RFC-0005

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L227](rfcs/0005-context.md#L227) | W = 200000，默认配置，E 分别为 183616 和 183617 | 已验证 | [context.zig L205](../src/context.zig#L205) · [thread/tests.zig L427](../src/thread/tests.zig#L427) | 精确数值边界及实测基线触发 |
| [L228](rfcs/0005-context.md#L228) | W = 32000，默认配置 | 部分 | [context.zig L205](../src/context.zig#L205) | 已验证 24000 边界，未显式断言小窗口保留目标 |
| [L229](rfcs/0005-context.md#L229) | W = 200000、E = 150000、M = 64000 | 已验证 | [context.zig L205](../src/context.zig#L205) | 49744 和显式 60000 的预算向量 |
| [L230](rfcs/0005-context.md#L230) | 固定开销或必要原文超过 U | 已验证 | [context.zig L205](../src/context.zig#L205) · [thread/tests.zig L443](../src/thread/tests.zig#L443) | 最大整数、硬限制和必要输入失败 |
| [L231](rfcs/0005-context.md#L231) | 最近完整步骤从新到旧分别为 8000、12000、5000 Token，空间充足 | 部分 | [context.zig L222](../src/context.zig#L222) · [context.zig L185](../src/context.zig#L185) | 完整步骤边界已测，缺 8000、12000、5000 精确向量 |
| [L232](rfcs/0005-context.md#L232) | 接近触发点或压缩中收到新指导 | 已验证 | [thread/tests.zig L357](../src/thread/tests.zig#L357) · [thread/tests.zig L427](../src/thread/tests.zig#L427) | 不提前启动会话，压缩时接受输入 |
| [L233](rfcs/0005-context.md#L233) | 工具执行中先后收到指导、两次 /compact 和另一条指导 | 部分 | [thread/tests.zig L401](../src/thread/tests.zig#L401) · [kernel.zig L688](../probes/kernel.zig#L688) | 手动请求合并与先配对后指导已测，缺两条指导穿插 |
| [L234](rfcs/0005-context.md#L234) | 独立压缩中启动 Turn，摘要失败或基线失效 | 部分 | [storage/tests.zig L577](../src/storage/tests.zig#L577) · [thread/tests.zig L357](../src/thread/tests.zig#L357) | 旧窗口恢复有覆盖，缺运行时基线失效后继续任务 |
| [L235](rfcs/0005-context.md#L235) | 活跃 Turn 跨多个工具批次，含并行和脚本调用 | 部分 | [context.zig L222](../src/context.zig#L222) · [storage/tests.zig L705](../src/storage/tests.zig#L705) · [kernel.zig L688](../probes/kernel.zig#L688) | 有步骤与工具边界，缺并行及嵌套脚本跨多个批次 |
| [L236](rfcs/0005-context.md#L236) | 压缩期间追加两条消息，随后重试请求 | 部分 | [thread/tests.zig L357](../src/thread/tests.zig#L357) · [thread/tests.zig L257](../src/thread/tests.zig#L257) | 压缩和重试分别测试，未串联 |
| [L237](rfcs/0005-context.md#L237) | 长轮次中仅保留第 91 至 100 步，恢复或分叉 | 未验证 | [thread.zig L566](../src/thread.zig#L566) | 未构造第 80、91 至 100 步的恢复分叉向量 |
| [L238](rfcs/0005-context.md#L238) | keepRecentTokens 为 0，最近一次请求因上下文溢出未获回复 | 部分 | [storage/tests.zig L663](../src/storage/tests.zig#L663) · [context.zig L222](../src/context.zig#L222) | 溢出重建和未回答输入保护分测 |
| [L239](rfcs/0005-context.md#L239) | 更换小窗口模型或指定更小的摘要模型 | 部分 | [thread/schedule.zig L299](../src/thread/schedule.zig#L299) · [thread/tests.zig L546](../src/thread/tests.zig#L546) · [thread/tests.zig L590](../src/thread/tests.zig#L590) | 独立预算和私有字段过滤已有证据，缺切换小模型并恢复 |
| [L240](rfcs/0005-context.md#L240) | 正常返回非空文本，部分或全部标题缺失 | 已验证 | [storage/tests.zig L490](../src/storage/tests.zig#L490) · [thread/tests.zig L357](../src/thread/tests.zig#L357) | 无标题或标题不完整的结果可发布 |
| [L241](rfcs/0005-context.md#L241) | 空白、仅推理、拒答、工具调用、截断、断流或超限 | 部分 | [thread/tests.zig L303](../src/thread/tests.zig#L303) · [thread/window.zig L117](../src/thread/window.zig#L117) | 已测非法摘要和取消，拒答与截断等组合未穷尽 |
| [L242](rfcs/0005-context.md#L242) | 分块压缩中途取消或基线失效 | 偏差 | [acceptance.py L192](../probes/acceptance.py#L192) · [thread/tests.zig L452](../src/thread/tests.zig#L452) | 取消可丢弃候选，配置失效仍能发布旧结果 |
| [L243](rfcs/0005-context.md#L243) | 连续压缩两次后恢复或分叉 | 已验证 | [storage/tests.zig L490](../src/storage/tests.zig#L490) | 连续压缩后只恢复最新摘要 |
| [L244](rfcs/0005-context.md#L244) | 摘要提到已取消的指导或结果未知的操作 | 未验证 | [thread/window.zig L109](../src/thread/window.zig#L109) | 摘要只作为文本投影，未用误导性内容做回归 |
| [L245](rfcs/0005-context.md#L245) | 摘要记录及指针发布后确认丢失 | 已验证 | [storage/tests.zig L490](../src/storage/tests.zig#L490) | 发布后失确认再核对，仅出现一份摘要 |
| [L246](rfcs/0005-context.md#L246) | 连续低收益、供应商再次溢出 | 部分 | [thread/tests.zig L488](../src/thread/tests.zig#L488) · [storage/tests.zig L663](../src/storage/tests.zig#L663) | 已验证硬上限与单次强制恢复，低收益次数由测试直接设置 |
| [L247](rfcs/0005-context.md#L247) | 首次发现、空目录、无 home 或无 ExecutionEnv | 部分 | [kernel.zig L40](../probes/kernel.zig#L40) · [kernel.zig L577](../probes/kernel.zig#L577) · [env/discovery.zig L64](../src/env/discovery.zig#L64) | 有无环境及缺省来源，未覆盖所有空目录组合 |
| [L248](rfcs/0005-context.md#L248) | 指令文件被等长文本替换，技能扫描中途取消 | 部分 | [env/discovery.zig L22](../src/env/discovery.zig#L22) · [kernel.zig L1424](../probes/kernel.zig#L1424) | 内容摘要与取消读取分测，缺扫描技能时取消 |
| [L249](rfcs/0005-context.md#L249) | read 后发现子目录指令，再次读取或压缩后访问 | 已验证 | [kernel.zig L631](../probes/kernel.zig#L631) · [kernel.zig L731](../probes/kernel.zig#L731) | 重新发现已保留文件，未改变来源不重复注入 |
| [L250](rfcs/0005-context.md#L250) | grep、glob 命中大量子目录 | 部分 | [thread/dispatch.zig L231](../src/thread/dispatch.zig#L231) · [env/discovery.zig L64](../src/env/discovery.zig#L64) | 按调用类型区分，未统计大量命中时的发现计数 |
| [L251](rfcs/0005-context.md#L251) | 写入检查失败、取消后收到旧回执 | 部分 | [kernel.zig L660](../probes/kernel.zig#L660) · [kernel.zig L936](../probes/kernel.zig#L936) | 发现失败和过期回执有覆盖，缺写入检查中取消 |
| [L252](rfcs/0005-context.md#L252) | 父子目录指令冲突，脚本首次写入子目录或前置钩子将写入改到该目录 | 已验证 | [kernel.zig L577](../probes/kernel.zig#L577) · [kernel.zig L936](../probes/kernel.zig#L936) | 新路径有未见指令时阻止写入并更新作用域 |
| [L253](rfcs/0005-context.md#L253) | 同名技能及失败的 /reload | 部分 | [env/discovery.zig L189](../src/env/discovery.zig#L189) · [cli.py L509](../probes/cli.py#L509) | 存在重名选择与重载失败保护，缺技能脚本未执行的联测 |
| [L254](rfcs/0005-context.md#L254) | 大型工具结果在请求中被裁剪，随后压缩或分叉时保留该步骤 | 偏差 | [thread.zig L1378](../src/thread.zig#L1378) · [model/provider.zig L269](../src/model/provider.zig#L269) | 对话发送整段活动 items，未见按目标预算重裁已有大工具结果的阶段 |
| [L255](rfcs/0005-context.md#L255) | 多次更新系统声明后压缩或分叉 | 部分 | [storage/tests.zig L490](../src/storage/tests.zig#L490) · [kernel.zig L731](../probes/kernel.zig#L731) | 首次新基线已测，缺连续声明更新后父子差量计数 |
| [L256](rfcs/0005-context.md#L256) | 只有物理换段，声明未变化 | 部分 | [storage/tests.zig L197](../src/storage/tests.zig#L197) · [storage/tests.zig L490](../src/storage/tests.zig#L490) | 普通换段和连续摘要分测，未核对所有中间基线次数 |
| [L257](rfcs/0005-context.md#L257) | 搜索旧段和读取过期输出 | 偏差 | [tools/read.zig L21](../src/tools/read.zig#L21) · [storage/tests.zig L985](../src/storage/tests.zig#L985) | 过期元数据在工具记录内，普通 read 不区分已清理和意外缺失 |

## RFC-0006

| 原文 | 场景 | 结论 | 证据 | 结果或待补边界 |
|---|---|---|---|---|
| [L376](rfcs/0006-host.md#L376) | Native、Embedded、WASM 驱动相同模型事件 | 已验证 | [embed.mjs L148](../probes/embed.mjs#L148) | 三宿主完整轨迹和最终文件一致 |
| [L377](rfcs/0006-host.md#L377) | 两个 Thread 共享实现但 cwd 不同，释放其中一个 | 未验证 | [env.zig L80](../src/env.zig#L80) | 缺共享实现的双 Thread 释放测试 |
| [L378](rfcs/0006-host.md#L378) | 首次发现、活跃 Turn、独立压缩或提交待确认时替换 env | 偏差 | [thread.zig L252](../src/thread.zig#L252) | 公开面没有运行时替换环境的操作，无法验证拒绝路径 |
| [L379](rfcs/0006-host.md#L379) | 空闲切换，候选发现失败后收到迟到回执 | 偏差 | [thread.zig L252](../src/thread.zig#L252) · [main.zig L413](../src/main.zig#L413) | 仅可在宿主重开会话，缺原实例原子替换及发现失败回滚 |
| [L380](rfcs/0006-host.md#L380) | 显式解释器不可用，或远程执行不提供 Shell | 部分 | [native/shell.zig L15](../src/native/shell.zig#L15) · [kernel.zig L498](../probes/kernel.zig#L498) | 显式解释器会检查，未验证不可用和远端组合 |
| [L381](rfcs/0006-host.md#L381) | 虚拟目录没有进程能力 | 已验证 | [embed.mjs L148](../probes/embed.mjs#L148) · [kernel.zig L197](../probes/kernel.zig#L197) · [kernel.zig L782](../probes/kernel.zig#L782) | 无 Shell 虚拟环境能读写、检索和执行脚本 |
| [L382](rfcs/0006-host.md#L382) | 相同结果分别全量、合并和零进度投递 | 部分 | [kernel.zig L434](../probes/kernel.zig#L434) | 进度不发布为正式结果，缺全量、合并、零进度三路对照 |
| [L383](rfcs/0006-host.md#L383) | 普通事件队列已满且提交确认到达 | 未验证 | [native/driver.zig L407](../src/native/driver.zig#L407) | 未构造事件队列饱和下的提交优先级场景 |
| [L384](rfcs/0006-host.md#L384) | 异步操作立即完成，随后销毁并恢复同一 Thread | 部分 | [embed.mjs L234](../probes/embed.mjs#L234) · [kernel.zig L1424](../probes/kernel.zig#L1424) | 已验证销毁重建和读取取消，缺旧异步回调跨实例投递 |
| [L385](rfcs/0006-host.md#L385) | C 输入在返回后释放，输出需要异步使用 | 已验证 | [embed.c L26](../probes/embed.c#L26) · [embed.mjs L50](../probes/embed.mjs#L50) | C 反复复用输入行，输出复制后推进，Wasm 调用后释放输入 |
| [L386](rfcs/0006-host.md#L386) | Wasm 内存增长、越界切片或编码版本不兼容 | 已验证 | [embed.mjs L68](../probes/embed.mjs#L68) · [embed.mjs L280](../probes/embed.mjs#L280) | 强制增长后重取内存视图，越界与版本错误被拒 |
| [L387](rfcs/0006-host.md#L387) | anthropic 仅配置模型、contextWindow 及环境变量中的 API Key | 部分 | [model/tests.zig L255](../src/model/tests.zig#L255) · [native/http.zig L85](../src/native/http.zig#L85) · [cli.py L509](../probes/cli.py#L509) | 预设和本地 Messages 有覆盖，未用真实 Anthropic 账号验证 |
| [L388](rfcs/0006-host.md#L388) | 同时配置多个凭据来源 | 部分 | [main.zig L141](../src/main.zig#L141) · [model/tests.zig L152](../src/model/tests.zig#L152) | 端点不匹配被拒，缺全部来源优先级及失效不回退矩阵 |
| [L389](rfcs/0006-host.md#L389) | 并发刷新和退出 | 部分 | [native/auth.zig L312](../src/native/auth.zig#L312) · [native/auth.zig L347](../src/native/auth.zig#L347) | 轮换并发和撤销分开测，缺同一时刻退出竞争 |
| [L390](rfcs/0006-host.md#L390) | SDK 替换凭据存储 | 未验证 | [native/http.zig L27](../src/native/http.zig#L27) | 已有宿主注入凭据入口，未做替换持久存储及恢复对照 |
| [L391](rfcs/0006-host.md#L391) | 表单提交、拒绝、关闭或父调用取消 | 部分 | [host/interaction.zig L135](../src/host/interaction.zig#L135) · [cli.py L870](../probes/cli.py#L870) · [mcp/modern.zig L121](../src/mcp/modern.zig#L121) | 覆盖提问和取消，缺共享连接双线程隔离 |
| [L392](rfcs/0006-host.md#L392) | URL 模式或非交互请求 | 部分 | [mcp/elicitation.zig L465](../src/mcp/elicitation.zig#L465) · [cli.py L870](../probes/cli.py#L870) | 验证 URL 展示及终端交互，缺真实浏览器导航与关闭 |
| [L393](rfcs/0006-host.md#L393) | 单独加载两个 mcp.json，同名服务更换目标 | 已验证 | [mcp.zig L1321](../src/mcp.zig#L1321) · [mcp.zig L1351](../src/mcp.zig#L1351) · [cli.py L741](../probes/cli.py#L741) | 服务器整项替换、授权和无连接配置检查 |
| [L394](rfcs/0006-host.md#L394) | 多个服务启动缓慢，首轮只剩 300 ms 宽限期 | 部分 | [mcp.zig L340](../src/mcp.zig#L340) · [cli.py L834](../probes/cli.py#L834) | 共享截止时间和慢服务有测试，缺多服务只余 300 ms |
| [L395](rfcs/0006-host.md#L395) | 共享连接断开，多个 Thread 同时需要恢复绑定 | 未验证 | [mcp.zig L340](../src/mcp.zig#L340) | 未实测多个 Thread 共享连接且同时断线恢复 |
| [L396](rfcs/0006-host.md#L396) | 一个服务失败，另一个通知目录变化 | 部分 | [cli.py L646](../probes/cli.py#L646) · [mcp.zig L1257](../src/mcp.zig#L1257) · [kernel.zig L1166](../probes/kernel.zig#L1166) | 目录通知与冻结分别验证，缺故障与通知同时发生 |
| [L397](rfcs/0006-host.md#L397) | 项目覆盖已有 Provider 地址或声明 MCP 命令 | 已验证 | [host/config.zig L254](../src/host/config.zig#L254) · [cli.py L741](../probes/cli.py#L741) | 项目变更需显式开启，服务端点覆盖被拒 |
| [L398](rfcs/0006-host.md#L398) | 设置 Thread 模型，临时 -m 覆盖后重启，随后清除 Thread 选择 | 部分 | [storage/tests.zig L788](../src/storage/tests.zig#L788) · [cli.py L870](../probes/cli.py#L870) | 持久化选择和恢复已测，缺临时覆盖再清除的完整顺序 |
| [L399](rfcs/0006-host.md#L399) | 非法 /reload 与临时 -m 覆盖 | 部分 | [cli.py L509](../probes/cli.py#L509) · [host/config.zig L254](../src/host/config.zig#L254) | 非法重载后会话继续，未覆盖临时选择联动 |
| [L400](rfcs/0006-host.md#L400) | 管道、无 TTY、空输入、冲突参数 | 已验证 | [host/cli.zig L232](../src/host/cli.zig#L232) · [cli.py L1154](../probes/cli.py#L1154) | 覆盖空输入、管道、冲突和终端边界 |
| [L401](rfcs/0006-host.md#L401) | 终端和 -p 请求改文件 | 部分 | [cli.py L870](../probes/cli.py#L870) · [cli.py L1154](../probes/cli.py#L1154) | 编辑与写入有回归，缺两种模式下创建和覆盖的对称测试 |
| [L402](rfcs/0006-host.md#L402) | -p 恢复已提交意图但无结果的 Shell 或默认 MCP 调用 | 部分 | [kernel.zig L510](../probes/kernel.zig#L510) · [kernel.zig L910](../probes/kernel.zig#L910) · [cli.py L609](../probes/cli.py#L609) | 低层不重发和 CLI 重启分测，缺真实命令及 MCP 失联后的退出码对照 |
| [L403](rfcs/0006-host.md#L403) | 流中断、取消、正常完成及 stdout 断开 | 部分 | [cli.py L371](../probes/cli.py#L371) · [main.zig L220](../src/main.zig#L220) | 正常、失败和取消有证据，未测 stdout 断开 |
| [L404](rfcs/0006-host.md#L404) | 窄屏、中文宽字符、长输出与控制字符 | 部分 | [host/terminal.zig L490](../src/host/terminal.zig#L490) · [host/tool_report.zig L304](../src/host/tool_report.zig#L304) · [cli.py L870](../probes/cli.py#L870) | Unicode、控制符及终端恢复有覆盖，缺窄屏宽字符布局断言 |
| [L405](rfcs/0006-host.md#L405) | 跨多个 Step 的嵌入恢复 | 部分 | [storage/tests.zig L490](../src/storage/tests.zig#L490) · [embed.mjs L234](../probes/embed.mjs#L234) | 三端同一钩子恢复已测，缺跨摘要、多 Step 的三端模型窗口比较 |
| [L406](rfcs/0006-host.md#L406) | 指导受理、重复提交、注入分别发生在三次输出中 | 部分 | [thread/tests.zig L37](../src/thread/tests.zig#L37) · [thread/tests.zig L86](../src/thread/tests.zig#L86) · [storage/tests.zig L112](../src/storage/tests.zig#L112) | 去重和注入分测，缺展示层按 EntryId 的三次更新 |
| [L407](rfcs/0006-host.md#L407) | 查询原回执失败或输入过大 | 偏差 | [acceptance.py L183](../probes/acceptance.py#L183) · [thread/tests.zig L215](../src/thread/tests.zig#L215) | 输入过大可拒绝，旧回执查找失败缺可用回送 |
| [L408](rfcs/0006-host.md#L408) | 独立压缩期间提交输入，随后按原 CallId 取消压缩 | 已验证 | [thread/tests.zig L357](../src/thread/tests.zig#L357) · [thread/tests.zig L452](../src/thread/tests.zig#L452) | 按首个 ID 取消摘要，继续已受理的请求 |
| [L409](rfcs/0006-host.md#L409) | 首次发现与写入前检查分别在 Native、C 和 Wasm 上完成 | 已验证 | [embed.mjs L164](../probes/embed.mjs#L164) | 三端逐项比较初始和写入前发现 |
| [L410](rfcs/0006-host.md#L410) | 异步宿主分块读取与目录遍历，期间取消一个并行请求 | 部分 | [kernel.zig L1424](../probes/kernel.zig#L1424) · [kernel.zig L467](../probes/kernel.zig#L467) | 并行取消和跨块短读分测，缺目录和文件混合取消的资源计数 |
| [L411](rfcs/0006-host.md#L411) | 开启两个工具钩子，分别驱动直接调用和脚本子调用 | 部分 | [embed.mjs L228](../probes/embed.mjs#L228) · [acceptance.py L221](../probes/acceptance.py#L221) | 双钩子和错误阶段已测，三端只回送空补丁 |
| [L412](rfcs/0006-host.md#L412) | 同一输入分别使用高级 API 与 step | 偏差 | [native/driver.zig L463](../src/native/driver.zig#L463) · [docs/rfcs/0006-host.md L7](../docs/rfcs/0006-host.md#L7) | NativeDriver 拒绝 hook，缺与 step 等价的完整高级调用路径 |
| [L413](rfcs/0006-host.md#L413) | 空数组、仅事件、仅动作或交错的事件与动作 | 部分 | [embed.mjs L148](../probes/embed.mjs#L148) · [thread/tests.zig L63](../src/thread/tests.zig#L63) | 完整顺序和纯事件有证据，未逐宿主覆盖空结果与订阅重入 |
