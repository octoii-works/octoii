# 七份 RFC 逐项验收矩阵

在 [29fbbf3a](https://github.com/octoii-works/octoii/commit/29fbbf3a41bdfcfdc83de031e708a8a6eeb209ee) 基础上补验最后七条缺少运行证据的场景。每个原文链接指向当前 RFC 中的完整判据。组合场景仍有条件未测时标为部分，未验证行中的实现链接只供定位。判据、复测命令及优先级见[验收报告](ACCEPTANCE.md)。[初次矩阵](https://github.com/octoii-works/octoii/blob/65380dbaae0833df7f3cd501b6046badb2fc9255/docs/ACCEPTANCE-MATRIX.md)保留历史判断。

## RFC-0000

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L92](rfcs/0000-architecture.md#L92) | 直接与脚本编辑 | 已验证 | [embed.mjs L149](../probes/embed.mjs#L149) · [embed.mjs L436](../probes/embed.mjs#L436) | 三端同一组请求帧和工具参数逐项比较，Chrome 另与 C 逐帧对照 |
| [L93](rfcs/0000-architecture.md#L93) | 中断后继续原编辑 | 已验证 | [embed.mjs L253](../probes/embed.mjs#L253) · [embed.mjs L279](../probes/embed.mjs#L279) | 固定编辑前置 Ticket，恢复前替换文件，直接和脚本路径各只编辑一次 |
| [L94](rfcs/0000-architecture.md#L94) | 目标消失、歧义、无关行变化 | 已验证 | [embed.mjs L139](../probes/embed.mjs#L139) · [embed.mjs L296](../probes/embed.mjs#L296) | 目标片段消失、歧义及无关行保留均有断言。未执行 Shell 的说明由固定回复提供 |
| [L102](rfcs/0000-architecture.md#L102) | 无 Store 的虚拟工作区，首次对话后进入子目录 | 部分 | [kernel.zig L581](../probes/kernel.zig#L581) · [kernel.zig L635](../probes/kernel.zig#L635) | 子树发现、增量注入已测，缺跨轮进目录和无额外记录的联合断言 |
| [L103](rfcs/0000-architecture.md#L103) | 输入回执不在内存，查询期间收到相同 RequestId | 已验证 | [rfc_audit.py L271](../probes/rfc_audit.py#L271) · [acceptance.py L505](../probes/acceptance.py#L505) | 第二条在查找中返回 Busy，由宿主排队重投。两次命中同一回执，状态和历史不变，失败单独验证 |
| [L104](rfcs/0000-architecture.md#L104) | 工具批次 A、B 执行时收到指导，B 的结果先提交后重启 | 已验证 | [kernel.zig L1329](../probes/kernel.zig#L1329) | 已提交 B、补 A，指导和声明顺序均核对 |
| [L105](rfcs/0000-architecture.md#L105) | 脚本子调用改参后执行，宿主再转换程序值 | 已验证 | [embed.mjs L248](../probes/embed.mjs#L248) · [embed.mjs L276](../probes/embed.mjs#L276) · [kernel.zig L1973](../probes/kernel.zig#L1973) | 子调用最终参数、恢复后程序值及实际派发次数一致 |
| [L106](rfcs/0000-architecture.md#L106) | 工具真实结果落盘后、输出转换前退出 | 已验证 | [kernel.zig L370](../probes/kernel.zig#L370) | 仅恢复转换，写入计数未增加 |
| [L107](rfcs/0000-architecture.md#L107) | 工具钩子恢复后，原工具暂时离线，随后被明确停用 | 部分 | [kernel.zig L2198](../probes/kernel.zig#L2198) · [acceptance.py L132](../probes/acceptance.py#L132) · [acceptance.py L231](../probes/acceptance.py#L231) | 同 Ticket 离线恢复、等待时停用、已撤销回执分别通过。缺三者同一次跨进程轨迹 |
| [L108](rfcs/0000-architecture.md#L108) | 独立压缩期间提交 A、B，A 的回执丢失后重启 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L537](../probes/acceptance.py#L537) · [storage/tests.zig L597](../src/storage/tests.zig#L597) | 核实丢失的确认，恢复后重投 A 得原回执，A、B 各一次，不再发独立摘要 |
| [L109](rfcs/0000-architecture.md#L109) | 压缩后修改配置、重启、发起首次对话请求 | 部分 | [storage/tests.zig L1360](../src/storage/tests.zig#L1360) · [kernel.zig L735](../probes/kernel.zig#L735) · [acceptance.py L278](../probes/acceptance.py#L278) | 选项快照和基线分别通过，缺压缩后更换配置、重启及首次请求重试完整串联 |
| [L110](rfcs/0000-architecture.md#L110) | 压缩中追加指导并切换到更小的模型 | 已验证 | [acceptance.py L537](../probes/acceptance.py#L537) · [acceptance.py L490](../probes/acceptance.py#L490) · [thread/tests.zig L548](../src/thread/tests.zig#L548) | 退避期间受理两条输入并切到小模型，旧候选失效，原任务与指导进入新请求 |
| [L111](rfcs/0000-architecture.md#L111) | 提交确认丢失时 CLI 必须退出 | 部分 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [native/driver.zig L408](../src/native/driver.zig#L408) | 已模拟未知提交和核实成功，缺真实 CLI 在核实失败时的退出行为 |
| [L112](rfcs/0000-architecture.md#L112) | 取消前 Shell 已派发，恢复时无可靠回执 | 已验证 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [kernel.zig L514](../probes/kernel.zig#L514) | 命令仅派发一次，取消后连续两次打开，首次收尾为 interrupted 和 cancelled，迟到结果无效 |

## RFC-0001

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L229](rfcs/0001-thread.md#L229) | 流式输出最后一个分片之后、结束判定之前追加输入，仍在本 Turn 处理一次 | 已验证 | [thread/tests.zig L86](../src/thread/tests.zig#L86) · [kernel.zig L2277](../probes/kernel.zig#L2277) | 最后一段追加输入，在下一请求中出现一次 |
| [L230](rfcs/0001-thread.md#L230) | 同一事件序列在内存宿主下两次运行，得到同序的 CallId、参数及终态 | 已验证 | [rfc_audit.py L162](../probes/rfc_audit.py#L162) | 两个独立内存实例逐项比较读取请求、参数、Ticket 和终态 |
| [L231](rfcs/0001-thread.md#L231) | 取消 A 后启动 B，再收到 A 的结果或取消请求，B 保持不变 | 已验证 | [acceptance.py L336](../probes/acceptance.py#L336) | 旧钩子回执和旧取消都不影响 B |
| [L232](rfcs/0001-thread.md#L232) | 改参沿用同一 Ticket | 已验证 | [rfc_audit.py L129](../probes/rfc_audit.py#L129) · [embed.mjs L254](../probes/embed.mjs#L254) | 同一 Ticket 改参，错阶段、父子互换和迟到回执均无输出 |
| [L233](rfcs/0001-thread.md#L233) | 工具停用与前置钩子交错时，旧回执不能触发已经停用的工具 | 已验证 | [kernel.zig L1151](../probes/kernel.zig#L1151) | 子工具撤销后原回执不能触发派发 |
| [L234](rfcs/0001-thread.md#L234) | 输入回执丢失并跨压缩重启，使用相同 RequestId 重发得到原 Receipt，内容变化时报冲突 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 重启后旧键相同内容命中，不同内容冲突 |
| [L235](rfcs/0001-thread.md#L235) | 首次发现尚未完成时不返回受理成功 | 已验证 | [rfc_audit.py L53](../probes/rfc_audit.py#L53) | 初次发现未结束时无受理，重投只返回原回执 |
| [L236](rfcs/0001-thread.md#L236) | 同键异内容和回执查询失败各返回一次 input_rejected | 已验证 | [acceptance.py L505](../probes/acceptance.py#L505) · [rfc_audit.py L53](../probes/rfc_audit.py#L53) · [kernel.zig L2277](../probes/kernel.zig#L2277) | 查询失败与内容冲突分别拒绝，确认丢失核实后仅一次受理 |
| [L237](rfcs/0001-thread.md#L237) | 独立压缩退避期间受理第一条新输入，分块或重试后用首次 CallId 取消压缩 | 已验证 | [acceptance.py L537](../probes/acceptance.py#L537) | 原摘要退避中启动任务，按首个 CallId 取消，重复取消无效 |
| [L238](rfcs/0001-thread.md#L238) | 结束提交尚未确认时到达新输入，确认后只创建一个新 Turn | 已验证 | [rfc_audit.py L436](../probes/rfc_audit.py#L436) | 结束提交待确认时收到 Busy，宿主排队重投一次。确认前后重复投递均不重复启动轮次或派发模型 |
| [L239](rfcs/0001-thread.md#L239) | 模型请求进行中受理指导，工具结果写入历史后注入 | 部分 | [kernel.zig L556](../probes/kernel.zig#L556) · [kernel.zig L1329](../probes/kernel.zig#L1329) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 序列和分叉分别覆盖，未做一次完整跨工具重启分叉 |
| [L240](rfcs/0001-thread.md#L240) | 压缩期间追加两条指导，下一次请求按顺序各包含一次 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L537](../probes/acceptance.py#L537) | 两条输入只进入对话，恢复后原样重试，历史没有重复 RequestId |
| [L241](rfcs/0001-thread.md#L241) | 两个读取逆序完成，分别在第一个结果提交前后重启 | 已验证 | [rfc_audit.py L462](../probes/rfc_audit.py#L462) | 在第二个读取结果首次入状态的提交前后分别重启，未发布时只重试未提交调用，已发布时只重试第一项。过期回送无效，历史与请求按声明顺序配对 |
| [L242](rfcs/0001-thread.md#L242) | 外部调用已生效但回执丢失时取消并重启 | 部分 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [kernel.zig L914](../probes/kernel.zig#L914) · [acceptance.py L382](../probes/acceptance.py#L382) | Shell 取消恢复与脚本 unsafe 已测，未用真实 MCP 计数确认外部生效后再崩溃 |
| [L243](rfcs/0001-thread.md#L243) | 在构建候选状态和 Output 切片的各分配点注入失败，验证上一状态仍可用，宿主未收到部分事件或动作 | 部分 | [thread/tests.zig L190](../src/thread/tests.zig#L190) · [thread/tests.zig L195](../src/thread/tests.zig#L195) · [storage/tests.zig L347](../src/storage/tests.zig#L347) · [embedding.zig L193](../src/embedding.zig#L193) | 正常、取消、持久化和编码路径有故障注入，未覆盖所有脚本与并行变更点 |
| [L244](rfcs/0001-thread.md#L244) | 同一提交先报告未知、再核实成功并收到迟到确认，只有一次 committed，且先于依赖它的终态和动作 | 已验证 | [kernel.zig L125](../probes/kernel.zig#L125) · [storage/tests.zig L74](../src/storage/tests.zig#L74) | 未知结果先核实，再发布终态，重复回执不推进 |
| [L245](rfcs/0001-thread.md#L245) | 仅改变 Execution 或配置的提交产生空 entries 通知 | 部分 | [storage/tests.zig L857](../src/storage/tests.zig#L857) · [storage/tests.zig L198](../src/storage/tests.zig#L198) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 独立状态提交、换段、压缩均有用例，缺跨三个边界的统一计费断言 |
| [L246](rfcs/0001-thread.md#L246) | 流式增量可只产生 Event | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [embed.mjs L164](../probes/embed.mjs#L164) · [thread/tests.zig L644](../src/thread/tests.zig#L644) | 流增量有序，观察者直接重入被拒绝，入队的输入只提交一次 |
| [L247](rfcs/0001-thread.md#L247) | 同一 prompt 的提交确认重复到达时只发一次 input_accepted | 已验证 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [thread/tests.zig L37](../src/thread/tests.zig#L37) · [kernel.zig L125](../probes/kernel.zig#L125) | 重复确认与显式重投的不同语义已覆盖 |

## RFC-0002

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L220](rfcs/0002-model.md#L220) | 逐字节切分包含中文的响应，再将多个事件合并投递 | 部分 | [model/tests.zig L88](../src/model/tests.zig#L88) | 按字节拆分中文已测，未与任意合并分帧的结果逐块对照 |
| [L221](rfcs/0002-model.md#L221) | 同一消息的两个文本块与另一位置的参数增量交错 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) | 两个文本块及交错参数按位置收束 |
| [L222](rfcs/0002-model.md#L222) | 两次调用缺失或共用供应商 ID，后一个先完成 | 部分 | [model/tests.zig L46](../src/model/tests.zig#L46) · [model/tests.zig L88](../src/model/tests.zig#L88) · [kernel.zig L1390](../probes/kernel.zig#L1390) | 缺供应商 ID 的处理和逆序结果分别覆盖，未复现共用 ID 的整链 |
| [L223](rfcs/0002-model.md#L223) | 已收到参数完成和 Item 完成，随后断流或报告截断 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) · [thread/tests.zig L146](../src/thread/tests.zig#L146) | 缺终态或不完整快照未进入工具派发 |
| [L224](rfcs/0002-model.md#L224) | 未开始的增量、冲突快照或超限位置 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) · [thread/tests.zig L146](../src/thread/tests.zig#L146) · [thread/tests.zig L236](../src/thread/tests.zig#L236) | 顺序错误、快照冲突和有界状态机 |
| [L225](rfcs/0002-model.md#L225) | 第一次尝试断流，重试中收到旧终态；新终态重复投递 | 部分 | [rfc_audit.py L115](../probes/rfc_audit.py#L115) · [model/tests.zig L88](../src/model/tests.zig#L88) | 原请求失败后旧终态及新终态重复均无效。断流后的完整工具派发仍缺联合向量 |
| [L226](rfcs/0002-model.md#L226) | 响应已提交，首个工具尚未执行时重启 | 已验证 | [embed.mjs L254](../probes/embed.mjs#L254) · [kernel.zig L370](../probes/kernel.zig#L370) | 编辑前置钩子和写入确认后恢复均不重发模型请求 |
| [L227](rfcs/0002-model.md#L227) | A 调用工具后切换 B 再回到 A | 部分 | [rfc_audit.py L314](../probes/rfc_audit.py#L314) · [model/tests.zig L46](../src/model/tests.zig#L46) | A→B→A 调用配对不变，B 未收到标记。首次组装就丢弃了签名，尚未证明对兼容目标恢复原签名 |
| [L228](rfcs/0002-model.md#L228) | reasoning 缺省、off 和不支持的等级 | 部分 | [model/provider.zig L157](../src/model/provider.zig#L157) · [host/config.zig L280](../src/host/config.zig#L280) | 有 off 和能力检查，缺三种协议逐级能力对照 |
| [L229](rfcs/0002-model.md#L229) | SDK 请求上限高于已知模型上限 | 部分 | [model/provider.zig L283](../src/model/provider.zig#L283) · [context.zig L152](../src/context.zig#L152) | 编码前检查显式上限，Thread 绑定中没有独立 M，未证实在发出模型 Effect 之前拒绝 |
| [L230](rfcs/0002-model.md#L230) | SDK 指定 maxOutputTokens 后修改配置并恢复 | 已验证 | [acceptance.py L278](../probes/acceptance.py#L278) · [storage/tests.zig L458](../src/storage/tests.zig#L458) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 已提交请求保留显式上限和推理参数，新偏好仅影响下一请求 |
| [L231](rfcs/0002-model.md#L231) | 压缩后首次对话请求前更换工具集，保留区间内仍有旧 system 差量 | 部分 | [kernel.zig L735](../probes/kernel.zig#L735) · [kernel.zig L1102](../probes/kernel.zig#L1102) | 声明重建与目录变化分开测试 |
| [L232](rfcs/0002-model.md#L232) | 基线随请求发布后、模型派发前中断 | 部分 | [storage/tests.zig L74](../src/storage/tests.zig#L74) · [storage/tests.zig L458](../src/storage/tests.zig#L458) | 有恢复和快照验证，缺中断在派发前时对系统记录条数的断言 |
| [L233](rfcs/0002-model.md#L233) | 在请求中途修改模型，随后发生原样重试 | 已验证 | [thread/tests.zig L514](../src/thread/tests.zig#L514) · [thread/tests.zig L259](../src/thread/tests.zig#L259) | 退避期间选择新模型，原重试沿用旧模型 |
| [L234](rfcs/0002-model.md#L234) | 完整输入 10000，缓存读 8000、写 0，输出 1500 含推理 500 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) · [context.zig L209](../src/context.zig#L209) · [native/http.zig L71](../src/native/http.zig#L71) | 缓存扣除、四项合计及 0.022 USD 向量 |
| [L235](rfcs/0002-model.md#L235) | 同一用量实报 0 USD，或无实报且缺缓存读单价 | 已验证 | [kernel.zig L2437](../probes/kernel.zig#L2437) · [model/tests.zig L190](../src/model/tests.zig#L190) | 缓存读缺价返回未知，实报零覆盖估价 |
| [L236](rfcs/0002-model.md#L236) | 连续临时失败，使用默认策略 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) · [thread/tests.zig L259](../src/thread/tests.zig#L259) | 五次默认延迟和停止条件 |
| [L237](rfcs/0002-model.md#L237) | 首次限流分别要求等待 10 秒和 61 秒 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) | 十秒与六十一秒边界 |
| [L238](rfcs/0002-model.md#L238) | 429 表示配额耗尽，或 SDK 将 maxRetries 设为 0 后断流 | 已验证 | [rfc_audit.py L104](../probes/rfc_audit.py#L104) · [model/tests.zig L190](../src/model/tests.zig#L190) | 零重试网络错误与配额失败保留用量，不发工具或计时器。另有 429 分类断言 |
| [L239](rfcs/0002-model.md#L239) | 首次尝试失败后同一 CallId 重试成功 | 已验证 | [rfc_audit.py L289](../probes/rfc_audit.py#L289) · [storage/tests.zig L413](../src/storage/tests.zig#L413) | 同 CallId 失败后成功，分记 10 和 20，恢复累计输入 30 |
| [L240](rfcs/0002-model.md#L240) | 收到累计用量 10、20 和最终值 20 | 部分 | [model.zig L65](../src/model.zig#L65) · [model/tests.zig L143](../src/model/tests.zig#L143) | 采用累计字段覆盖，有流式更新用例，缺 10、20、20 向量 |
| [L241](rfcs/0002-model.md#L241) | messages 同批两个 tool_use，结果逆序返回且有新指导 | 部分 | [model/tests.zig L46](../src/model/tests.zig#L46) · [kernel.zig L1329](../probes/kernel.zig#L1329) | 单调用投影和批次逆序分别验证，缺 Messages 双调用带指导 |
| [L242](rfcs/0002-model.md#L242) | messages 参数跨多个 SSE 事件，块完成后断流、报错或 max_tokens 截断 | 部分 | [model/tests.zig L143](../src/model/tests.zig#L143) · [embed.mjs L154](../probes/embed.mjs#L154) | 已覆盖分片、断流、截断和完整终态，缺 Messages 报错后派发计数 |
| [L243](rfcs/0002-model.md#L243) | messages 缺省输出上限并在重试前更改配置 | 部分 | [context.zig L209](../src/context.zig#L209) · [native/http.zig L39](../src/native/http.zig#L39) | 缺省预算和来源绑定有实现，修改配置后可能直接拒绝恢复，未验证原值重试 |
| [L244](rfcs/0002-model.md#L244) | 内存 Provider 与内置协议返回等价的固定响应 | 部分 | [model/tests.zig L309](../src/model/tests.zig#L309) · [kernel.zig L224](../probes/kernel.zig#L224) | 协议快照对齐，缺自定义 Provider 同输入对照 |
| [L245](rfcs/0002-model.md#L245) | 同一 Provider 下两个模型的窗口与模态不同 | 部分 | [host/config.zig L280](../src/host/config.zig#L280) · [cli.py L617](../probes/cli.py#L617) | 独立模型能力及摘要端点有例，兄弟模型间模态隔离未完整断言 |
| [L246](rfcs/0002-model.md#L246) | 同名服务更换端点后恢复请求 | 部分 | [credentials.zig L54](../probes/credentials.zig#L54) · [oauth.py L195](../probes/oauth.py#L195) | 服务地址变化在查询凭据前停止，原地址恢复成功。缺含私有续传数据的具体样例 |
| [L247](rfcs/0002-model.md#L247) | 内置 HTTP、宿主替换传输和外部 Provider | 已验证 | [kernel.zig L2514](../probes/kernel.zig#L2514) | 本机 HTTP 与宿主传输的请求字节一致。三条路径均拒绝无参数写入、派发一次读取，调用配对、缓存、推理及费用一致，重复终态无效 |
| [L248](rfcs/0002-model.md#L248) | 同一 Provider 下只有一个模型指定 completions | 已验证 | [model/tests.zig L293](../src/model/tests.zig#L293) · [host/config.zig L280](../src/host/config.zig#L280) | 协议覆盖与缺省选择 |
| [L249](rfcs/0002-model.md#L249) | 离线加载只有 Provider 预设的安装 | 部分 | [model/tests.zig L293](../src/model/tests.zig#L293) · [cli.py L581](../probes/cli.py#L581) | 可通过 SDK 枚举空目录预设且离线校验不联网，未验证 CLI 无模型列出预设 |

## RFC-0003

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L664](rfcs/0003-tools.md#L664) | 只读 FileSystem，无 Shell | 部分 | [kernel.zig L502](../probes/kernel.zig#L502) | 只读工具面已测，未对脚本和发现逐项断言 |
| [L665](rfcs/0003-tools.md#L665) | 文件打开后改名，在原路径创建另一个文件 | 已验证 | [readers.zig L190](../probes/readers.zig#L190) | 原句柄仍读到旧字节，新句柄读到替换内容 |
| [L666](rfcs/0003-tools.md#L666) | 底层多次短读、跨块 UTF-8、末尾与越界偏移 | 已验证 | [readers.zig L190](../probes/readers.zig#L190) · [kernel.zig L471](../probes/kernel.zig#L471) | 短读、UTF-8 跨块、越过末尾和偏移加法溢出都有断言 |
| [L667](rfcs/0003-tools.md#L667) | 空目录、大目录、重复使用名称缓冲区 | 部分 | [readers.zig L131](../probes/readers.zig#L131) · [readers.zig L190](../probes/readers.zig#L190) | 实测了目录内容及释放，缺空目录、大目录、复用名称缓冲区的联合断言 |
| [L668](rfcs/0003-tools.md#L668) | 符号链接指向文件、目录或缺失目标 | 已验证 | [readers.zig L190](../probes/readers.zig#L190) | 文件、目录和悬空链接均报告 symlink，打开跟随目标，悬空时 FileNotFound |
| [L669](rfcs/0003-tools.md#L669) | 文件与目录读取中取消、发生错误或提前达到预算 | 部分 | [readers.zig L131](../probes/readers.zig#L131) · [readers.zig L161](../probes/readers.zig#L161) · [kernel.zig L471](../probes/kernel.zig#L471) | 普通完成、延迟取消及末尾取消均只关闭一次，缺普通错误和预算提前退出时的关闭计数 |
| [L670](rfcs/0003-tools.md#L670) | POSIX 宿主操作 Windows 目标，Windows 宿主操作 POSIX 目标 | 部分 | [kernel.zig L2110](../probes/kernel.zig#L2110) | macOS 和 WASI 使用 Windows 目标路径，缺真实 Windows 驱动 POSIX 文件系统 |
| [L671](rfcs/0003-tools.md#L671) | 路径含 `~`、`$HOME` 或符号链接后的 `..` | 已验证 | [readers.zig L190](../probes/readers.zig#L190) · [kernel.zig L2110](../probes/kernel.zig#L2110) | 验证 home 展开、缺少 home、变量字面量及链接后父目录的真实访问 |
| [L672](rfcs/0003-tools.md#L672) | 并发创建大小写别名，同时有普通 edit | 已验证 | [readers.zig L288](../probes/readers.zig#L288) | 模拟不区分大小写的后端。首次创建阻塞时发起别名创建和已有文件编辑，核对共享锁、互斥回调和最终内容 |
| [L673](rfcs/0003-tools.md#L673) | 两个 ExecutionEnv 使用同一文件系统的不同 cwd，经别名修改同一文件 | 部分 | [readers.zig L131](../probes/readers.zig#L131) · [tools.zig L167](../src/tools.zig#L167) | 不同 cwd 共享实现的并发读取通过，缺经别名同时编辑及独立命名空间写入互不阻塞 |
| [L674](rfcs/0003-tools.md#L674) | 新文件位于缺失的多级目录 | 已验证 | [readers.zig L190](../probes/readers.zig#L190) | 新建多级父目录并写入，再次打开逐字节核对 |
| [L675](rfcs/0003-tools.md#L675) | read 遇到超限单行后还有正文 | 部分 | [kernel.zig L471](../probes/kernel.zig#L471) | 首行超长后能继续，未验证最后一行超长 |
| [L676](rfcs/0003-tools.md#L676) | grep、glob 提前达到字节上限 | 已验证 | [readers.zig L242](../probes/readers.zig#L242) | 140 个长路径，条数上限为 200，按 nextOffset 逐页核对排序、无遗漏和无重复 |
| [L677](rfcs/0003-tools.md#L677) | grep 返回超长匹配行且无后续结果 | 已验证 | [rfc_audit.py L214](../probes/rfc_audit.py#L214) · [search.zig L91](../src/tools/search.zig#L91) | 四种字符宽度的长行末尾均保留完整命中，预览不超过 512 字节，末页无继续偏移 |
| [L678](rfcs/0003-tools.md#L678) | 直接和脚本 edit 以不同顺序替换两处相邻原文 | 部分 | [kernel.zig L201](../probes/kernel.zig#L201) · [embed.mjs L303](../probes/embed.mjs#L303) | 多处替换与脚本编辑分别验证，缺相邻片段反序对照 |
| [L679](rfcs/0003-tools.md#L679) | UTF-8 BOM 与 CRLF 文件用 LF 匹配首段 | 已验证 | [kernel.zig L201](../probes/kernel.zig#L201) · [kernel.zig L206](../probes/kernel.zig#L206) | 同一向量验证 BOM、换行及末行 |
| [L680](rfcs/0003-tools.md#L680) | 同一批次分别编辑混合换行文件中的 LF 行和 CRLF 行 | 部分 | [kernel.zig L201](../probes/kernel.zig#L201) · [tools/edit.zig L50](../src/tools/edit.zig#L50) | 混合换行输入已测，缺两处同时插入多行 |
| [L681](rfcs/0003-tools.md#L681) | 两处候选仅换行风格不同，或 old 的缩进不符 | 部分 | [embed.mjs L303](../probes/embed.mjs#L303) · [tools/edit.zig L23](../src/tools/edit.zig#L23) | 已测多候选，缺只差换行与缩进的组合 |
| [L682](rfcs/0003-tools.md#L682) | 空数组、顶层 old/new、重复或重叠匹配、仅在替换后才能匹配 | 部分 | [kernel.zig L201](../probes/kernel.zig#L201) · [tools.zig L96](../src/tools.zig#L96) | 已测重叠原子失败，缺全组无效输入对照 |
| [L683](rfcs/0003-tools.md#L683) | 仅通过 grep 获取唯一目标片段，执行 edit 前其他行被修改 | 部分 | [embed.mjs L303](../probes/embed.mjs#L303) · [tools/edit.zig L24](../src/tools/edit.zig#L24) | 保留无关改动已测，未走仅 grep 的路径 |
| [L684](rfcs/0003-tools.md#L684) | write 使用相同路径先后写入两次 | 已验证 | [readers.zig L190](../probes/readers.zig#L190) | 同一路径先写 prior 再写 x，无旧尾 |
| [L685](rfcs/0003-tools.md#L685) | 基线不变，同一非空命名空间增加工具、改变 Schema 或调整注册顺序 | 已验证 | [rfc_audit.py L352](../probes/rfc_audit.py#L352) · [rfc_audit.py L389](../probes/rfc_audit.py#L389) | 可见说明不变时，重排、Schema 修改和增删不追加声明，重放看到原签名，下一次脚本可查到新增工具和新签名 |
| [L686](rfcs/0003-tools.md#L686) | 新增命名空间、修改其描述或移除最后一个可见工具 | 已验证 | [rfc_audit.py L352](../probes/rfc_audit.py#L352) · [catalog.zig L82](../src/codemode/catalog.zig#L82) | 命名空间增删和描述变更只更新 codemode，同描述的增删、重排和 Schema 更新无额外声明，外部工具未暴露 |
| [L687](rfcs/0003-tools.md#L687) | 禁用 execute 或构造摘要请求 | 部分 | [model/tests.zig L346](../src/model/tests.zig#L346) · [thread.zig L268](../src/thread.zig#L268) | 摘要无工具声明，禁用 execute 后的提示区块未单测 |
| [L688](rfcs/0003-tools.md#L688) | 按完整名称查询，另有同名片段出现在其他描述中 | 已验证 | [acceptance.py L644](../probes/acceptance.py#L644) | 精确名称优先且包含路径、描述、签名，无工具派发 |
| [L689](rfcs/0003-tools.md#L689) | 按命名空间分页后重放，宿主已增加新工具 | 已验证 | [rfc_audit.py L352](../probes/rfc_audit.py#L352) · [rfc_audit.py L389](../probes/rfc_audit.py#L389) | 同命名空间增加排序更靠前的工具，重启后两页仍按原顺序且偏移正确，新脚本搜索到新目录 |
| [L690](rfcs/0003-tools.md#L690) | 两个 MCP 服务提供同一 URI，服务自身也有 read_resource 工具 | 部分 | [mcp/resources.zig L159](../src/mcp/resources.zig#L159) · [mcp/resources.zig L199](../src/mcp/resources.zig#L199) · [mcp.zig L1233](../src/mcp.zig#L1233) | 分服务资源路由已测，缺同名服务工具碰撞组合 |
| [L691](rfcs/0003-tools.md#L691) | 两个命名空间注册同名工具 | 部分 | [cli.py L762](../probes/cli.py#L762) · [kernel.zig L786](../probes/kernel.zig#L786) | 两个服务同名工具已调用，缺钩子及重放同时核对 |
| [L692](rfcs/0003-tools.md#L692) | 命名空间含连字符，工具原名含点 | 已验证 | [kernel.zig L1170](../probes/kernel.zig#L1170) | 含连字符与点的完整名称经括号调用并重放 |
| [L693](rfcs/0003-tools.md#L693) | 外部名称缺少命名空间或与内置入口冲突 | 已验证 | [kernel.zig L1015](../probes/kernel.zig#L1015) · [codemode/catalog.zig L27](../src/codemode/catalog.zig#L27) | 非法名称、重名、保留入口 |
| [L694](rfcs/0003-tools.md#L694) | 外部工具省略 executionMode 和 replay | 部分 | [tools.zig L8](../src/tools.zig#L8) · [kernel.zig L786](../probes/kernel.zig#L786) | 缺省值在类型中，未同时验证串行调度和中断 |
| [L695](rfcs/0003-tools.md#L695) | 前置钩子的 action 分别为 skip 和 failed | 已验证 | [acceptance.py L600](../probes/acceptance.py#L600) | 两个分支均无派发且诊断不同 |
| [L696](rfcs/0003-tools.md#L696) | 顶层直接调用外部工具或脚本递归 execute | 已验证 | [acceptance.py L667](../probes/acceptance.py#L667) · [acceptance.py L644](../probes/acceptance.py#L644) | 直接外部与递归脚本都失败，无子派发 |
| [L697](rfcs/0003-tools.md#L697) | 父 execute 已启动，子写入的前置钩子尚未返回，此时停用工具 | 已验证 | [acceptance.py L165](../probes/acceptance.py#L165) · [kernel.zig L2127](../probes/kernel.zig#L2127) | 子写入前停用，旧回执未派发，原生控制路径也覆盖撤销 |
| [L698](rfcs/0003-tools.md#L698) | 两个钩子均关闭，或只启用其中一个 | 已验证 | [acceptance.py L165](../probes/acceptance.py#L165) · [acceptance.py L687](../probes/acceptance.py#L687) · [embed.mjs L248](../probes/embed.mjs#L248) | 无钩子、单独前置、单独后置及父子双阶段均按调用身份交付 |
| [L699](rfcs/0003-tools.md#L699) | read 的 limit 为字符串，前置钩子修复为整数 | 已验证 | [acceptance.py L613](../probes/acceptance.py#L613) | 字符串数字修复后只派发一次，保留 Ticket |
| [L700](rfcs/0003-tools.md#L700) | 参数不是对象、超过资源上限或入口不可用 | 部分 | [rfc_audit.py L194](../probes/rfc_audit.py#L194) · [acceptance.py L311](../probes/acceptance.py#L311) · [acceptance.py L663](../probes/acceptance.py#L663) | 非对象不进钩子，同批合法调用仍可处理。超大参数与同批合法调用待联测 |
| [L701](rfcs/0003-tools.md#L701) | 前置钩子替换写入路径，新目录存在未见指令 | 已验证 | [kernel.zig L581](../probes/kernel.zig#L581) · [kernel.zig L940](../probes/kernel.zig#L940) | 改参后的最终路径触发发现，新指令阻止写入 |
| [L702](rfcs/0003-tools.md#L702) | 改参后仍有非法字段或尝试更换工具 | 已验证 | [rfc_audit.py L194](../probes/rfc_audit.py#L194) · [kernel.zig L261](../probes/kernel.zig#L261) | 替换仍含未知字段时拒绝，不重新询问，成功改参复用原身份 |
| [L703](rfcs/0003-tools.md#L703) | 仅替换 structuredOutput，或仅替换 output | 已验证 | [rfc_audit.py L129](../probes/rfc_audit.py#L129) | 文本和结构化补丁分别生效，无结构化声明时脚本只取转换后的文本 |
| [L704](rfcs/0003-tools.md#L704) | 补丁省略 structuredOutput、显式置 null 或返回不合规值 | 部分 | [rfc_audit.py L129](../probes/rfc_audit.py#L129) · [acceptance.py L640](../probes/acceptance.py#L640) | 省略和显式 null 有独立断言，缺补丁越界且同时保留原用量的向量 |
| [L705](rfcs/0003-tools.md#L705) | 后置转换失败或尝试修改 status、usage | 已验证 | [rfc_audit.py L194](../probes/rfc_audit.py#L194) · [acceptance.py L406](../probes/acceptance.py#L406) · [embed.mjs L254](../probes/embed.mjs#L254) | 禁止修改 status 或 usage，非法帧拒绝后可回送失败，保留真实状态且不交付原文 |
| [L706](rfcs/0003-tools.md#L706) | 读取 A 后等待编辑 B 的前置钩子，重启期间 A 改变且 B 的目标片段消失 | 已验证 | [embed.mjs L139](../probes/embed.mjs#L139) · [embed.mjs L254](../probes/embed.mjs#L254) | edit 前改变输入，脚本不重复读取，消失片段拒绝 |
| [L707](rfcs/0003-tools.md#L707) | 参数相同的两次调用，第二次执行前重启 | 部分 | [kernel.zig L224](../probes/kernel.zig#L224) · [kernel.zig L840](../probes/kernel.zig#L840) | 有两次读取与脚本重启，缺同参数第二次调用前重启 |
| [L708](rfcs/0003-tools.md#L708) | 并行读取 B 已交付并提交，A 待决时重启 | 已验证 | [kernel.zig L840](../probes/kernel.zig#L840) · [codemode.zig L271](../src/codemode.zig#L271) | 已提交 B 先交付，重放后顺序和竞速结果保留 |
| [L709](rfcs/0003-tools.md#L709) | 交付读取结果的提交成功后、脚本处理该值前崩溃 | 已验证 | [kernel.zig L840](../probes/kernel.zig#L840) | B 的交付提交后直接销毁，恢复只重新派发 A |
| [L710](rfcs/0003-tools.md#L710) | 重放产生的调用数不同或绑定契约不兼容 | 已验证 | [kernel.zig L1027](../probes/kernel.zig#L1027) · [kernel.zig L1170](../probes/kernel.zig#L1170) | 真实脚本声明及契约漂移均阻止继续执行 |
| [L711](rfcs/0003-tools.md#L711) | 父结果与 Store 已提交但未返回模型时重启 | 部分 | [kernel.zig L840](../probes/kernel.zig#L840) · [kernel.zig L1252](../probes/kernel.zig#L1252) | 结果与 Store 原子核实，缺返回模型前冷启动的 VM 计数 |
| [L712](rfcs/0003-tools.md#L712) | execute 重放时遇到已提交意图但无结果的 write | 部分 | [kernel.zig L914](../probes/kernel.zig#L914) | 已测可捕获的未知副作用，未二次重启验证 |
| [L713](rfcs/0003-tools.md#L713) | 脚本捕获一次拒绝，随后正常返回 | 已验证 | [kernel.zig L914](../probes/kernel.zig#L914) | 已捕获拒绝并正常返回脚本结果 |
| [L714](rfcs/0003-tools.md#L714) | 图文交替、日志穿插并显式返回 | 部分 | [kernel.zig L1218](../probes/kernel.zig#L1218) · [kernel.zig L1298](../probes/kernel.zig#L1298) | 图文与日志分别验证，缺交错返回值和进度开关对照 |
| [L715](rfcs/0003-tools.md#L715) | 输出文本和图片后抛错 | 部分 | [kernel.zig L786](../probes/kernel.zig#L786) | 文本后抛错已测，缺图片和已执行副作用计数 |
| [L716](rfcs/0003-tools.md#L716) | 文本超限且完整文件保存失败 | 已验证 | [acceptance.py L670](../probes/acceptance.py#L670) · [kernel.zig L1919](../probes/kernel.zig#L1919) | 保存失败保留首尾和必要附件，删除无效路径 |
| [L717](rfcs/0003-tools.md#L717) | 同一脚本覆盖、删除、保存 null 并修改读取副本 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) | 固定键序、显式 null、删除及副本隔离 |
| [L718](rfcs/0003-tools.md#L718) | 超出容量后捕获错误，或脚本写入后未捕获异常 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) · [kernel.zig L786](../probes/kernel.zig#L786) | 捕获超限保留旧值，未捕获失败丢弃本轮写入 |
| [L719](rfcs/0003-tools.md#L719) | 脚本返回 null、undefined 或循环引用 | 已验证 | [acceptance.py L644](../probes/acceptance.py#L644) | null、undefined、循环对象三种返回 |
| [L720](rfcs/0003-tools.md#L720) | 直接与脚本调用省略 timeout，模拟运行超过 10 分钟 | 已验证 | [kernel.zig L2473](../probes/kernel.zig#L2473) · [long_shell.py L15](../probes/long_shell.py#L15) | 两条路径均传递空截止时间，接受模拟耗时 601 秒的结果。真实 PTY 超过十分钟仍运行，取消后各返回一次终态 |
| [L721](rfcs/0003-tools.md#L721) | 指定 timeout，命令持续输出或提前关闭管道 | 部分 | [kernel.zig L412](../probes/kernel.zig#L412) · [native/shell.zig L123](../src/native/shell.zig#L123) | 有超时部分输出，未覆盖持续输出及提前关闭两种管道 |
| [L722](rfcs/0003-tools.md#L722) | argv 参数包含空格和通配符 | 已验证 | [kernel.zig L412](../probes/kernel.zig#L412) | argv 原样保留空格与通配符 |
| [L723](rfcs/0003-tools.md#L723) | 覆盖、删除、设空和关闭继承 | 部分 | [kernel.zig L412](../probes/kernel.zig#L412) · [native/shell.zig L59](../src/native/shell.zig#L59) | 已测关闭继承，缺覆盖、删除和空值组合 |
| [L724](rfcs/0003-tools.md#L724) | 远端超量输出，进度消费者阻塞 | 部分 | [kernel.zig L1881](../probes/kernel.zig#L1881) · [kernel.zig L1654](../probes/kernel.zig#L1654) | 非阻塞进度及附件导入均有实测，缺远端完整文件可读性和阻塞消费者联合验证 |
| [L725](rfcs/0003-tools.md#L725) | 日志写满或后代持有输出管道 | 部分 | [native/shell.zig L123](../src/native/shell.zig#L123) · [env/output.zig L78](../src/env/output.zig#L78) | 代码有文件上限和排空截止，未实测写满或后代占管道 |
| [L726](rfcs/0003-tools.md#L726) | 自然退出和取消竞争 | 已验证 | [shell.zig L192](../src/native/shell.zig#L192) · [kernel.zig L2473](../probes/kernel.zig#L2473) | 四次在进程退出但管道仍未关闭时发起取消，按已有退出码 7 返回，保留输出。另验证重复投递工具结果无效 |
| [L727](rfcs/0003-tools.md#L727) | 指定 cwd 后再省略 cwd | 已验证 | [kernel.zig L2445](../probes/kernel.zig#L2445) | 第一次在子目录设置并导出变量，第二次省略 cwd 后回到原目录且无遗留变量 |
| [L728](rfcs/0003-tools.md#L728) | shell 已派发，结果提交前终止实例 | 已验证 | [kernel.zig L514](../probes/kernel.zig#L514) | 已提交 Shell 意图不重复派发，按中断配对 |
| [L729](rfcs/0003-tools.md#L729) | 同名工具契约不兼容、参数漂移或重放 Blob 缺失 | 部分 | [kernel.zig L1027](../probes/kernel.zig#L1027) · [kernel.zig L1170](../probes/kernel.zig#L1170) · [storage/tests.zig L1139](../src/storage/tests.zig#L1139) | 参数和绑定漂移已测，附件缺失只验证了分叉 |
| [L730](rfcs/0003-tools.md#L730) | 脚本提前返回或等待永远无法完成的 Promise | 已验证 | [kernel.zig L974](../probes/kernel.zig#L974) · [codemode.zig L302](../src/codemode.zig#L302) | 脱离调用被取消，未决 Promise 不空转 |
| [L731](rfcs/0003-tools.md#L731) | 计算预算充足时连续等待 2000 个已解决的 Promise | 已验证 | [acceptance.py L644](../probes/acceptance.py#L644) | 2000 次已完成 Promise 同次返回，无 timer |
| [L732](rfcs/0003-tools.md#L732) | 主 Promise 永远待决且没有子调用 | 已验证 | [codemode.zig L302](../src/codemode.zig#L302) | 无法推进的 Promise 给出失败并释放 VM |
| [L733](rfcs/0003-tools.md#L733) | 100 个独立 read 并行提交 | 已验证 | [rfc_audit.py L174](../probes/rfc_audit.py#L174) | 逆序取出在途请求，100 个路径各执行一次，峰值 8，Promise.all 按原序交付 |
| [L734](rfcs/0003-tools.md#L734) | 长时间等待子调用后恢复 | 部分 | [kernel.zig L1102](../probes/kernel.zig#L1102) · [codemode.zig L79](../src/codemode.zig#L79) | 同一 VM 保持计算状态，缺长等待与跨重启剩余额度对照 |
| [L735](rfcs/0003-tools.md#L735) | 无限循环、微任务持续增长、内存耗尽或日志过量 | 部分 | [codemode.zig L302](../src/codemode.zig#L302) · [kernel.zig L1298](../probes/kernel.zig#L1298) | 同步和异步死循环、长日志已测，缺真实堆耗尽恢复 |
| [L736](rfcs/0003-tools.md#L736) | shell 非零退出且返回合规结构化值 | 部分 | [kernel.zig L412](../probes/kernel.zig#L412) · [thread/script.zig L34](../src/thread/script.zig#L34) | 原生退出码已测，未验证脚本消费非零结果 |
| [L737](rfcs/0003-tools.md#L737) | 外部定义与内置工具重名 | 已验证 | [kernel.zig L1015](../probes/kernel.zig#L1015) | 注册碰撞被拒绝 |
| [L738](rfcs/0003-tools.md#L738) | 同一内置工具经直接调用与脚本调用 | 部分 | [embed.mjs L154](../probes/embed.mjs#L154) · [kernel.zig L940](../probes/kernel.zig#L940) | 读改回读已对照，未逐个比较六个内置工具 |
| [L739](rfcs/0003-tools.md#L739) | 并发工具声明 unsafe，恢复时改为 safe | 部分 | [kernel.zig L1170](../probes/kernel.zig#L1170) | 覆盖 safe 改 unsafe，缺反向策略与并发组合 |
| [L740](rfcs/0003-tools.md#L740) | 默认值、必填可空值、越界整数和未知字段 | 部分 | [acceptance.py L421](../probes/acceptance.py#L421) · [rfc_audit.py L194](../probes/rfc_audit.py#L194) | 页限制、显式 null、未知字段均验证。缺必填可空字段与默认值联合向量 |
| [L741](rfcs/0003-tools.md#L741) | Provider 简化了可见 Schema | 部分 | [acceptance.py L445](../probes/acceptance.py#L445) · [rfc_audit.py L194](../probes/rfc_audit.py#L194) | 最终非法参数不派发，未从实际简化 Schema 的 Provider 发起同一用例 |
| [L742](rfcs/0003-tools.md#L742) | 外部声明含组合约束、嵌套本地引用与递归分支 | 部分 | [codemode/runtime.js L127](../src/codemode/runtime.js#L127) · [codemode/catalog.zig L31](../src/codemode/catalog.zig#L31) | 已有局部引用及降级渲染，未验证嵌套递归、组合和零网络 |
| [L743](rfcs/0003-tools.md#L743) | 脚本传入字符串 "42" 和未声明字段，钩子修改其中一项 | 已验证 | [rfc_audit.py L129](../probes/rfc_audit.py#L129) | 钩子只改 extra，派发时 n 仍为字符串 42，字段均保留 |
| [L744](rfcs/0003-tools.md#L744) | 外部工具已成功执行但宿主报告输出不可用 | 部分 | [thread/script.zig L53](../src/thread/script.zig#L53) · [thread/dispatch.zig L301](../src/thread/dispatch.zig#L301) | 缺结构化值有拒绝路径，未重启核对状态和副作用数 |
| [L745](rfcs/0003-tools.md#L745) | 进度显示过文本，最终 output 为空 | 部分 | [kernel.zig L438](../probes/kernel.zig#L438) · [thread/script.zig L54](../src/thread/script.zig#L54) | 临时进度与最终结果分离，缺空输出程序值断言 |
| [L746](rfcs/0003-tools.md#L746) | 进度中断后恢复已派发的外部调用 | 部分 | [kernel.zig L914](../probes/kernel.zig#L914) · [kernel.zig L438](../probes/kernel.zig#L438) | 进度和不明外部副作用分别已测 |
| [L747](rfcs/0003-tools.md#L747) | 结果同时携带 Diff 和摘要 | 部分 | [host/tool_report.zig L312](../src/host/tool_report.zig#L312) · [model/tests.zig L46](../src/model/tests.zig#L46) | UI 预览和模型过滤分别覆盖，未同时断言同一结果 |

## RFC-0004

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L336](rfcs/0004-storage.md#L336) | 成功、失败、取消后分别模拟终态确认丢失 | 已验证 | [rfc_audit.py L17](../probes/rfc_audit.py#L17) | 不同终态均在写入后丢确认，核实后各一条 turn_end，恢复无事件 |
| [L337](rfcs/0004-storage.md#L337) | 仅受理带附件的指导后重启并重投相同 RequestId | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [message.zig L125](../src/message.zig#L125) | 指导恢复和图文引用分开验证，缺带图指导重投 |
| [L338](rfcs/0004-storage.md#L338) | 指导已追加到文件，在 State 替换前后分别中断 | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [storage/tests.zig L597](../src/storage/tests.zig#L597) | 旧尾和新状态均有证据，未覆盖指导注入时全部边界 |
| [L339](rfcs/0004-storage.md#L339) | 取消后又完成一轮并压缩 | 部分 | [storage/tests.zig L1428](../src/storage/tests.zig#L1428) · [cli.py L1096](../probes/cli.py#L1096) | 分页和按 ID 读取跨段未处理指导，CLI 取消后再完成并压缩。latestTurn 独立用例的最后终态是 cancelled |
| [L340](rfcs/0004-storage.md#L340) | 独立压缩中受理 A、B，摘要发布前后分别崩溃 | 已验证 | [storage/tests.zig L597](../src/storage/tests.zig#L597) | 摘要原子发布两侧均恢复原轮次及指导，不重发摘要 |
| [L341](rfcs/0004-storage.md#L341) | 独立压缩退避时重启两次 | 已验证 | [acceptance.py L584](../probes/acceptance.py#L584) | 独立摘要退避重启两次，无旧计时器、补发受理或额外计费 |
| [L342](rfcs/0004-storage.md#L342) | 空闲时手动压缩失败且有用量 | 已验证 | [acceptance.py L636](../probes/acceptance.py#L636) | 只有 usage，累计 input 123，无 turn_end |
| [L343](rfcs/0004-storage.md#L343) | 摘要含换行、引号和代码片段 | 部分 | [storage/tests.zig L587](../src/storage/tests.zig#L587) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 行内换行和重载已测，缺引号及代码片段组合 |
| [L344](rfcs/0004-storage.md#L344) | 分块摘要成功后发布确认丢失 | 部分 | [storage/tests.zig L806](../src/storage/tests.zig#L806) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 分块中断与单摘要丢确认分别验证，缺全链计费 |
| [L345](rfcs/0004-storage.md#L345) | 同一轮追加指导后工具返回，随后压缩或分叉 | 部分 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [kernel.zig L1329](../probes/kernel.zig#L1329) | 位置、原键隔离与配对分别覆盖，未逐字段比对 |
| [L346](rfcs/0004-storage.md#L346) | 长轮次的起始消息已进入摘要，随后恢复并追加指导 | 部分 | [storage/tests.zig L772](../src/storage/tests.zig#L772) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 已有轮次内切点和旧回执，缺同轮跨段恢复联合场景 |
| [L347](rfcs/0004-storage.md#L347) | 时间戳相同或回拨 | 部分 | [history_window.py L16](../probes/history_window.py#L16) · [thread/recovery.zig L75](../src/thread/recovery.zig#L75) | 回拨样本可恢复，缺跨同时间戳的消息次序断言 |
| [L348](rfcs/0004-storage.md#L348) | 连续两次纯状态提交 | 已验证 | [rfc_audit.py L88](../probes/rfc_audit.py#L88) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 两次配置只推进 revision，核实丢确认并忽略旧确认，历史不变 |
| [L349](rfcs/0004-storage.md#L349) | 两类日志均已追加但 State 未发布 | 部分 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [kernel.zig L1681](../probes/kernel.zig#L1681) | 两类未发布记录分开验证 |
| [L350](rfcs/0004-storage.md#L350) | Store 未变时连续提交 100 个子调用结果 | 部分 | [kernel.zig L840](../probes/kernel.zig#L840) · [codemode/log.zig L23](../src/codemode/log.zig#L23) | 按游标增量追加，未测连续 100 个结果的字节增长 |
| [L351](rfcs/0004-storage.md#L351) | 终态发布前后中断日志清理 | 部分 | [kernel.zig L1252](../probes/kernel.zig#L1252) · [kernel.zig L1681](../probes/kernel.zig#L1681) · [storage/tests.zig L1326](../src/storage/tests.zig#L1326) | 发布两侧分别有清理证据，缺同一会话的完整切点注入 |
| [L352](rfcs/0004-storage.md#L352) | 空闲、仅执行进度变化、普通两次提交 | 已验证 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [storage/tests.zig L857](../src/storage/tests.zig#L857) · [kernel.zig L125](../probes/kernel.zig#L125) | 空追加与终态清除均有恢复断言 |
| [L353](rfcs/0004-storage.md#L353) | 追加、同步、改名前后中断或写满 | 部分 | [storage/tests.zig L74](../src/storage/tests.zig#L74) · [storage/tests.zig L1221](../src/storage/tests.zig#L1221) · [storage/tests.zig L1266](../src/storage/tests.zig#L1266) | 覆盖历史写完和改名后，缺磁盘写满与逐个同步点故障 |
| [L354](rfcs/0004-storage.md#L354) | 相同位置、相同长度、不同字节 | 已验证 | [storage/tests.zig L242](../src/storage/tests.zig#L242) · [storage/tests.zig L302](../src/storage/tests.zig#L302) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) | 同长内容替换触发冲突，前段同样核对 |
| [L355](rfcs/0004-storage.md#L355) | 丢失确认、重复确认、旧写者延迟提交 | 部分 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [storage/tests.zig L74](../src/storage/tests.zig#L74) · [native/store.zig L104](../src/native/store.zig#L104) | 迟到确认和锁检查有证据，未复现失锁后旧写者延迟写入 |
| [L356](rfcs/0004-storage.md#L356) | 截断 UTF-8、非法完整行、未知版本、越界字段 | 部分 | [storage/tests.zig L267](../src/storage/tests.zig#L267) · [storage/tests.zig L280](../src/storage/tests.zig#L280) · [storage/tests.zig L302](../src/storage/tests.zig#L302) | 版本与损坏拒绝有证据，未做完整 UTF-8 截断矩阵 |
| [L357](rfcs/0004-storage.md#L357) | 写入前发现请求在途时重启，与 running 已确认后重启 | 部分 | [kernel.zig L370](../probes/kernel.zig#L370) · [kernel.zig L315](../probes/kernel.zig#L315) | 有钩子和 running 恢复，缺 write 路径检查中断前后对照 |
| [L358](rfcs/0004-storage.md#L358) | 前置钩子改参，running 确认后崩溃 | 部分 | [kernel.zig L261](../probes/kernel.zig#L261) · [kernel.zig L315](../probes/kernel.zig#L315) · [kernel.zig L940](../probes/kernel.zig#L940) | 改参和中断分测，未核对 safe 修改后的最终参数不重问 |
| [L359](rfcs/0004-storage.md#L359) | 后置转换前、最终值落盘后分别中断 | 部分 | [embed.mjs L252](../probes/embed.mjs#L252) · [kernel.zig L370](../probes/kernel.zig#L370) · [acceptance.py L406](../probes/acceptance.py#L406) | 已验证只恢复后置转换，缺实际成功转换提交后与拒绝提交后的两组重启对照 |
| [L360](rfcs/0004-storage.md#L360) | 脚本收到转换值后重启，宿主转换逻辑已变 | 部分 | [rfc_audit.py L129](../probes/rfc_audit.py#L129) · [embed.mjs L276](../probes/embed.mjs#L276) | 显式 null 可交付，恢复前置及后置均有测试。缺值确认后更换转换逻辑的重放 |
| [L361](rfcs/0004-storage.md#L361) | 逆序完成的安全读取、已确认写入、脚本交付中断 | 已验证 | [kernel.zig L1329](../probes/kernel.zig#L1329) · [kernel.zig L370](../probes/kernel.zig#L370) · [kernel.zig L840](../probes/kernel.zig#L840) | 已提交的并行结果、写入、脚本交付不再次执行 |
| [L362](rfcs/0004-storage.md#L362) | unsafe 意图确认后分别在派发前、外部生效后中断 | 部分 | [kernel.zig L315](../probes/kernel.zig#L315) · [kernel.zig L914](../probes/kernel.zig#L914) | 以已确认意图恢复，缺真实外部生效和派发前的双向对照 |
| [L363](rfcs/0004-storage.md#L363) | 恢复中任一重放策略为 unsafe、未声明或找不到原工具 | 部分 | [kernel.zig L914](../probes/kernel.zig#L914) · [kernel.zig L1170](../probes/kernel.zig#L1170) | 策略变动有测试，缺原工具消失与完成结果同时存在 |
| [L364](rfcs/0004-storage.md#L364) | 同一 safe 调用在相同进度连续中断五次 | 已验证 | [acceptance.py L435](../probes/acceptance.py#L435) | 前四次按原调用递增，第五次生成 restart_limit |
| [L365](rfcs/0004-storage.md#L365) | 两个容器共享同一 FileSystem.id 和 cwd，恢复时只有另一个容器 | 部分 | [tools.zig L357](../src/tools.zig#L357) · [storage/tests.zig L385](../src/storage/tests.zig#L385) | 绑定包含 Shell 名与目标，缺同目录不同容器命令测试 |
| [L366](rfcs/0004-storage.md#L366) | 空闲时分叉到不同 env | 部分 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [thread.zig L737](../src/thread.zig#L737) | 仅复制窗口，缺更换环境后父子并行发现 |
| [L367](rfcs/0004-storage.md#L367) | 取消未决 Shell 后重启两次 | 已验证 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [kernel.zig L514](../probes/kernel.zig#L514) | 仅一次派发，取消后首次恢复产生一条 interrupted 和一条 cancelled，第二次无重放 |
| [L368](rfcs/0004-storage.md#L368) | 工具成功结果的 Store 确认丢失 | 已验证 | [embed.mjs L200](../probes/embed.mjs#L200) · [kernel.zig L1252](../probes/kernel.zig#L1252) | 工具结果提交后丢确认，核对字节并复用 |
| [L369](rfcs/0004-storage.md#L369) | 物理换段时追加输入、确认丢失 | 部分 | [storage/tests.zig L198](../src/storage/tests.zig#L198) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) | 物理换段与分叉分段有测试，缺普通指导跨段丢确认 |
| [L370](rfcs/0004-storage.md#L370) | 十万条历史记录位于 from 之前 | 已验证 | [history_window.py L16](../probes/history_window.py#L16) | 十万条合成前缀，记录恢复用量和进程 RSS，移走首段复测 |
| [L371](rfcs/0004-storage.md#L371) | 末段恰好达到 8 MiB，随后仅改配置，再提交两行 | 已验证 | [tests.zig L1480](../src/storage/tests.zig#L1480) | 实盘以完整用户消息填满首段，空历史配置提交未建第二段，回复与轮次终态一起换段，恢复后没有重复基线 |
| [L372](rfcs/0004-storage.md#L372) | 压缩发布未换段，随后普通追加触发换段 | 部分 | [storage/tests.zig L198](../src/storage/tests.zig#L198) · [storage/tests.zig L510](../src/storage/tests.zig#L510) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) | 跨段和压缩分别验证，缺工具调用与结果分居两段 |
| [L373](rfcs/0004-storage.md#L373) | from 在旧段末尾，压缩期间又受理新任务 | 部分 | [history_window.py L16](../probes/history_window.py#L16) · [storage/tests.zig L597](../src/storage/tests.zig#L597) | 旧段末尾切点和压缩期间新任务分别覆盖 |
| [L374](rfcs/0004-storage.md#L374) | 摘要指针指向其他类型、行中间或未提交区域 | 已验证 | [history_window.py L89](../probes/history_window.py#L89) | 非摘要行、行中、已发布尾后均报 Corrupt，原状态字节不变 |
| [L375](rfcs/0004-storage.md#L375) | 仅更新显式偏好后重启，重复确认同一提交 | 已验证 | [rfc_audit.py L88](../probes/rfc_audit.py#L88) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 只提交偏好，确认丢失后重启恢复原配置，历史偏移不变 |
| [L376](rfcs/0004-storage.md#L376) | 脚本成功后确认丢失，随后压缩、分叉并在子端删键 | 部分 | [kernel.zig L840](../probes/kernel.zig#L840) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 子端删键不影响父端，未在同一场景先完成压缩 |
| [L377](rfcs/0004-storage.md#L377) | 分叉后删除父 Thread | 已验证 | [cli.py L545](../probes/cli.py#L545) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 移走父目录后重载，验证副本、模型、Store、回执隔离 |
| [L378](rfcs/0004-storage.md#L378) | 复用大型结果和图片 | 部分 | [kernel.zig L1218](../probes/kernel.zig#L1218) · [storage/tests.zig L1139](../src/storage/tests.zig#L1139) · [kernel.zig L1252](../probes/kernel.zig#L1252) | 已测图片引用去重与损坏，未覆盖任意大型结果和恢复依赖 |

## RFC-0005

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L227](rfcs/0005-context.md#L227) | W = 200000，默认配置，E 分别为 183616 和 183617 | 已验证 | [context.zig L209](../src/context.zig#L209) · [thread/tests.zig L429](../src/thread/tests.zig#L429) | 精确数值边界及实测基线触发 |
| [L228](rfcs/0005-context.md#L228) | W = 32000，默认配置 | 部分 | [context.zig L209](../src/context.zig#L209) | 已验证 24000 边界，未显式断言小窗口保留目标 |
| [L229](rfcs/0005-context.md#L229) | W = 200000、E = 150000、M = 64000 | 已验证 | [context.zig L209](../src/context.zig#L209) | 49744 和显式 60000 的预算向量 |
| [L230](rfcs/0005-context.md#L230) | 固定开销或必要原文超过 U | 已验证 | [context.zig L209](../src/context.zig#L209) · [thread/tests.zig L445](../src/thread/tests.zig#L445) | 最大整数、硬限制和必要输入失败 |
| [L231](rfcs/0005-context.md#L231) | 最近完整步骤从新到旧分别为 8000、12000、5000 Token，空间充足 | 部分 | [context.zig L226](../src/context.zig#L226) · [context.zig L189](../src/context.zig#L189) | 完整步骤边界已测，缺 8000、12000、5000 精确向量 |
| [L232](rfcs/0005-context.md#L232) | 接近触发点或压缩中收到新指导 | 已验证 | [thread/tests.zig L359](../src/thread/tests.zig#L359) · [thread/tests.zig L429](../src/thread/tests.zig#L429) | 不提前启动会话，压缩时接受输入 |
| [L233](rfcs/0005-context.md#L233) | 工具执行中先后收到指导、两次 /compact 和另一条指导 | 部分 | [thread/tests.zig L403](../src/thread/tests.zig#L403) · [kernel.zig L692](../probes/kernel.zig#L692) | 手动请求合并与先配对后指导已测，缺两条指导穿插 |
| [L234](rfcs/0005-context.md#L234) | 独立压缩中启动 Turn，摘要失败或基线失效 | 已验证 | [acceptance.py L537](../probes/acceptance.py#L537) · [thread/tests.zig L359](../src/thread/tests.zig#L359) | 基线失效或未完成摘要都保留原任务与指导，重新选择目标 |
| [L235](rfcs/0005-context.md#L235) | 活跃 Turn 跨多个工具批次，含并行和脚本调用 | 部分 | [context.zig L226](../src/context.zig#L226) · [storage/tests.zig L772](../src/storage/tests.zig#L772) · [kernel.zig L692](../probes/kernel.zig#L692) | 有步骤与工具边界，缺并行及嵌套脚本跨多个批次 |
| [L236](rfcs/0005-context.md#L236) | 压缩期间追加两条消息，随后重试请求 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L537](../probes/acceptance.py#L537) | 两条输入按受理顺序进入下一请求，原样重试无重复历史 |
| [L237](rfcs/0005-context.md#L237) | 长轮次中仅保留第 91 至 100 步，恢复或分叉 | 已验证 | [tests.zig L1535](../src/storage/tests.zig#L1535) | 同一轮 99 次 execute 加最终回复。第 1 步任务和第 80 步指导只进入摘要输入，恢复、分叉和重开子端均只见摘要和末十步 |
| [L238](rfcs/0005-context.md#L238) | keepRecentTokens 为 0，最近一次请求因上下文溢出未获回复 | 部分 | [storage/tests.zig L730](../src/storage/tests.zig#L730) · [context.zig L226](../src/context.zig#L226) | 溢出重建和未回答输入保护分测 |
| [L239](rfcs/0005-context.md#L239) | 更换小窗口模型或指定更小的摘要模型 | 部分 | [thread/schedule.zig L352](../src/thread/schedule.zig#L352) · [thread/tests.zig L548](../src/thread/tests.zig#L548) · [thread/tests.zig L592](../src/thread/tests.zig#L592) | 独立预算和私有字段过滤已有证据，缺切换小模型并恢复 |
| [L240](rfcs/0005-context.md#L240) | 正常返回非空文本，部分或全部标题缺失 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [thread/tests.zig L359](../src/thread/tests.zig#L359) | 无标题或标题不完整的结果可发布 |
| [L241](rfcs/0005-context.md#L241) | 空白、仅推理、拒答、工具调用、截断、断流或超限 | 部分 | [thread/tests.zig L305](../src/thread/tests.zig#L305) · [thread/window.zig L117](../src/thread/window.zig#L117) | 已测非法摘要和取消，拒答与截断等组合未穷尽 |
| [L242](rfcs/0005-context.md#L242) | 分块压缩中途取消或基线失效 | 部分 | [thread/tests.zig L454](../src/thread/tests.zig#L454) · [acceptance.py L521](../probes/acceptance.py#L521) | 分块取消、变更后切回原模型分别通过，缺多块摘要已生成中间候选时切换绑定 |
| [L243](rfcs/0005-context.md#L243) | 连续压缩两次后恢复或分叉 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 连续压缩后只恢复最新摘要 |
| [L244](rfcs/0005-context.md#L244) | 摘要提到已取消的指导或结果未知的操作 | 已验证 | [rfc_audit.py L304](../probes/rfc_audit.py#L304) | 摘要中写入取消任务和未知 Shell 结果，未启动任务，重启仍空闲 |
| [L245](rfcs/0005-context.md#L245) | 摘要记录及指针发布后确认丢失 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 发布后失确认再核对，仅出现一份摘要 |
| [L246](rfcs/0005-context.md#L246) | 连续低收益、供应商再次溢出 | 部分 | [thread/tests.zig L490](../src/thread/tests.zig#L490) · [storage/tests.zig L730](../src/storage/tests.zig#L730) | 已验证硬上限与单次强制恢复，低收益次数由测试直接设置 |
| [L247](rfcs/0005-context.md#L247) | 首次发现、空目录、无 home 或无 ExecutionEnv | 部分 | [kernel.zig L44](../probes/kernel.zig#L44) · [kernel.zig L581](../probes/kernel.zig#L581) · [env/discovery.zig L64](../src/env/discovery.zig#L64) | 有无环境及缺省来源，未覆盖所有空目录组合 |
| [L248](rfcs/0005-context.md#L248) | 指令文件被等长文本替换，技能扫描中途取消 | 部分 | [readers.zig L161](../probes/readers.zig#L161) · [kernel.zig L581](../probes/kernel.zig#L581) | 取消读取技能头时文件与目录各关闭一次。缺同长度替换和保留已有索引的联合验证 |
| [L249](rfcs/0005-context.md#L249) | read 后发现子目录指令，再次读取或压缩后访问 | 已验证 | [kernel.zig L635](../probes/kernel.zig#L635) · [kernel.zig L735](../probes/kernel.zig#L735) | 重新发现已保留文件，未改变来源不重复注入 |
| [L250](rfcs/0005-context.md#L250) | grep、glob 命中大量子目录 | 部分 | [thread/dispatch.zig L281](../src/thread/dispatch.zig#L281) · [env/discovery.zig L64](../src/env/discovery.zig#L64) | 按调用类型区分，未统计大量命中时的发现计数 |
| [L251](rfcs/0005-context.md#L251) | 写入检查失败、取消后收到旧回执 | 已验证 | [acceptance.py L345](../probes/acceptance.py#L345) · [kernel.zig L581](../probes/kernel.zig#L581) | 写前发现失败和取消均不写入，过期回执无动作 |
| [L252](rfcs/0005-context.md#L252) | 父子目录指令冲突，脚本首次写入子目录或前置钩子将写入改到该目录 | 已验证 | [kernel.zig L581](../probes/kernel.zig#L581) · [kernel.zig L940](../probes/kernel.zig#L940) | 新路径有未见指令时阻止写入并更新作用域 |
| [L253](rfcs/0005-context.md#L253) | 同名技能及失败的 /reload | 部分 | [env/discovery.zig L189](../src/env/discovery.zig#L189) · [cli.py L617](../probes/cli.py#L617) | 存在重名选择与重载失败保护，缺技能脚本未执行的联测 |
| [L254](rfcs/0005-context.md#L254) | 大型工具结果在请求中被裁剪，随后压缩或分叉时保留该步骤 | 已验证 | [rfc_audit.py L229](../probes/rfc_audit.py#L229) · [schedule.zig L75](../src/thread/schedule.zig#L75) | 小窗口保留配对和首尾，重启及改配置后重试预览一致，压缩旧步骤后切回大窗口恢复 50000 字节原文 |
| [L255](rfcs/0005-context.md#L255) | 多次更新系统声明后压缩或分叉 | 部分 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [kernel.zig L735](../probes/kernel.zig#L735) | 首次新基线已测，缺连续声明更新后父子差量计数 |
| [L256](rfcs/0005-context.md#L256) | 只有物理换段，声明未变化 | 部分 | [storage/tests.zig L198](../src/storage/tests.zig#L198) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 普通换段和连续摘要分测，未核对所有中间基线次数 |
| [L257](rfcs/0005-context.md#L257) | 搜索旧段和读取过期输出 | 已验证 | [tests.zig L198](../src/storage/tests.zig#L198) · [tests.zig L1082](../src/storage/tests.zig#L1082) · [fs.zig L13](../src/native/fs.zig#L13) | 内置 grep 查到封存段中的原请求，原生 read 区分已清理的输出、意外删除和普通缺失，核对正文与诊断 |

## RFC-0006

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L389](rfcs/0006-host.md#L389) | Native、Embedded、WASM 驱动相同模型事件 | 已验证 | [embed.mjs L420](../probes/embed.mjs#L420) · [browser.html L87](../probes/browser.html#L87) | Zig、C、Node WASI 回放一致，Chrome 核对 C 的原始帧 |
| [L390](rfcs/0006-host.md#L390) | 两个 Thread 共享实现但 cwd 不同，释放其中一个 | 部分 | [readers.zig L131](../probes/readers.zig#L131) · [mcp.zig L1448](../src/mcp.zig#L1448) | 共享文件系统、独立 cwd 和一方释放均有实测。缺同时在途命令与共享连接的释放对照 |
| [L391](rfcs/0006-host.md#L391) | 首次发现、活跃 Turn、独立压缩或提交待确认时替换 env | 部分 | [kernel.zig L1812](../probes/kernel.zig#L1812) · [thread.zig L278](../src/thread.zig#L278) | 活跃轮次和初始发现时拒绝切换，缺独立压缩和未确认提交各自的动态断言 |
| [L392](rfcs/0006-host.md#L392) | 空闲切换，候选发现失败后收到迟到回执 | 已验证 | [kernel.zig L1812](../probes/kernel.zig#L1812) · [embed.mjs L377](../probes/embed.mjs#L377) | 候选撤回和发现失败不更换来源，迟到回执无效，通过后指令和工具整体更新 |
| [L393](rfcs/0006-host.md#L393) | 显式解释器不可用，或远程执行不提供 Shell | 部分 | [native/shell.zig L26](../src/native/shell.zig#L26) · [kernel.zig L502](../probes/kernel.zig#L502) | 显式解释器会检查，未验证不可用和远端组合 |
| [L394](rfcs/0006-host.md#L394) | 虚拟目录没有进程能力 | 已验证 | [embed.mjs L154](../probes/embed.mjs#L154) · [kernel.zig L201](../probes/kernel.zig#L201) · [kernel.zig L786](../probes/kernel.zig#L786) | 无 Shell 虚拟环境能读写、检索和执行脚本 |
| [L395](rfcs/0006-host.md#L395) | 相同结果分别全量、合并和零进度投递 | 部分 | [kernel.zig L438](../probes/kernel.zig#L438) | 进度不发布为正式结果，缺全量、合并、零进度三路对照 |
| [L396](rfcs/0006-host.md#L396) | 普通事件队列已满且提交确认到达 | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [native/driver.zig L564](../src/native/driver.zig#L564) | 队列满载时按实际提交位置核实丢失确认，64 个分片和一条指导无重复 |
| [L397](rfcs/0006-host.md#L397) | 异步操作立即完成，随后销毁并恢复同一 Thread | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [browser.html L87](../probes/browser.html#L87) | 原生立即完成后销毁恢复，旧尝试无效。浏览器 12 个同 Ticket 旧回调在宿主层丢弃 |
| [L398](rfcs/0006-host.md#L398) | C 输入在返回后释放，输出需要异步使用 | 已验证 | [embed.c L44](../probes/embed.c#L44) · [embed.mjs L52](../probes/embed.mjs#L52) | C 反复复用输入行，输出复制后推进，Wasm 调用后释放输入 |
| [L399](rfcs/0006-host.md#L399) | Wasm 内存增长、越界切片或编码版本不兼容 | 已验证 | [embed.mjs L70](../probes/embed.mjs#L70) · [embed.mjs L415](../probes/embed.mjs#L415) | 强制增长后重取内存视图，越界与版本错误被拒 |
| [L400](rfcs/0006-host.md#L400) | anthropic 仅配置模型、contextWindow 及环境变量中的 API Key | 部分 | [host/config.zig L405](../src/host/config.zig#L405) · [oauth.py L195](../probes/oauth.py#L195) · [credentials.zig L54](../probes/credentials.zig#L54) | 环境密钥及 Messages 头、路径、匿名和 401 分测；缺仅用 anthropic 预设的同一条网络轨迹 |
| [L401](rfcs/0006-host.md#L401) | 同时配置多个凭据来源 | 已验证 | [host/config.zig L351](../src/host/config.zig#L351) · [host/config.zig L405](../src/host/config.zig#L405) · [oauth.py L195](../probes/oauth.py#L195) · [credentials.zig L46](../probes/credentials.zig#L46) | 来源顺序、错误不回退、匿名、认证失败及合成标记不泄露均有断言 |
| [L402](rfcs/0006-host.md#L402) | 并发刷新和退出 | 已验证 | [oauth.py L109](../probes/oauth.py#L109) · [native/auth.zig L128](../src/native/auth.zig#L128) | 本地 HTTPS 多进程轮换仅一次，退出后不恢复，其他记录不丢失 |
| [L403](rfcs/0006-host.md#L403) | SDK 替换凭据存储 | 已验证 | [credentials.zig L54](../probes/credentials.zig#L54) · [oauth.py L195](../probes/oauth.py#L195) | 自定义存储不依赖默认文件，同名换端点恢复时未发送请求，原目标重试重新解析 |
| [L404](rfcs/0006-host.md#L404) | 表单提交、拒绝、关闭或父调用取消 | 部分 | [host/interaction.zig L135](../src/host/interaction.zig#L135) · [cli.py L986](../probes/cli.py#L986) · [mcp/modern.zig L121](../src/mcp/modern.zig#L121) | 覆盖提问和取消，缺共享连接双线程隔离 |
| [L405](rfcs/0006-host.md#L405) | URL 模式或非交互请求 | 部分 | [mcp/elicitation.zig L465](../src/mcp/elicitation.zig#L465) · [cli.py L986](../probes/cli.py#L986) | 验证 URL 展示及终端交互，缺真实浏览器导航与关闭 |
| [L406](rfcs/0006-host.md#L406) | 单独加载两个 mcp.json，同名服务更换目标 | 已验证 | [mcp.zig L1336](../src/mcp.zig#L1336) · [mcp.zig L1366](../src/mcp.zig#L1366) · [cli.py L857](../probes/cli.py#L857) | 服务器整项替换、授权和无连接配置检查 |
| [L407](rfcs/0006-host.md#L407) | 多个服务启动缓慢，首轮只剩 300 ms 宽限期 | 部分 | [mcp.zig L353](../src/mcp.zig#L353) · [cli.py L950](../probes/cli.py#L950) | 共享截止时间和慢服务有测试，缺多服务只余 300 ms |
| [L408](rfcs/0006-host.md#L408) | 共享连接断开，多个 Thread 同时需要恢复绑定 | 部分 | [mcp.zig L1448](../src/mcp.zig#L1448) · [cli.py L406](../probes/cli.py#L406) | 双 Thread 同时重连共用一次启动，断线恢复无重复副作用。缺旧连接迟到目录更新的注入 |
| [L409](rfcs/0006-host.md#L409) | 一个服务失败，另一个通知目录变化 | 部分 | [cli.py L762](../probes/cli.py#L762) · [mcp.zig L1272](../src/mcp.zig#L1272) · [kernel.zig L1170](../probes/kernel.zig#L1170) | 目录通知与冻结分别验证，缺故障与通知同时发生 |
| [L410](rfcs/0006-host.md#L410) | 项目覆盖已有 Provider 地址或声明 MCP 命令 | 已验证 | [host/config.zig L280](../src/host/config.zig#L280) · [cli.py L857](../probes/cli.py#L857) | 项目变更需显式开启，服务端点覆盖被拒 |
| [L411](rfcs/0006-host.md#L411) | 设置 Thread 模型，临时 -m 覆盖后重启，随后清除 Thread 选择 | 部分 | [storage/tests.zig L857](../src/storage/tests.zig#L857) · [cli.py L986](../probes/cli.py#L986) | 持久化选择和恢复已测，缺临时覆盖再清除的完整顺序 |
| [L412](rfcs/0006-host.md#L412) | 非法 /reload 与临时 -m 覆盖 | 部分 | [cli.py L617](../probes/cli.py#L617) · [host/config.zig L280](../src/host/config.zig#L280) | 非法重载后会话继续，未覆盖临时选择联动 |
| [L413](rfcs/0006-host.md#L413) | 管道、无 TTY、空输入、冲突参数 | 已验证 | [host/cli.zig L256](../src/host/cli.zig#L256) · [cli.py L1302](../probes/cli.py#L1302) | 覆盖空输入、管道、冲突和终端边界 |
| [L414](rfcs/0006-host.md#L414) | 终端和 -p 请求改文件 | 部分 | [cli.py L986](../probes/cli.py#L986) · [cli.py L1302](../probes/cli.py#L1302) | 编辑与写入有回归，缺两种模式下创建和覆盖的对称测试 |
| [L415](rfcs/0006-host.md#L415) | -p 恢复已提交意图但无结果的 Shell 或默认 MCP 调用 | 部分 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [cli.py L406](../probes/cli.py#L406) | Shell 两次重启与 stdio 中断及等待路径均已测，缺真实 -p 进程在 MCP 已执行未提交时被终止的组合 |
| [L416](rfcs/0006-host.md#L416) | 流中断、取消、正常完成及 stdout 断开 | 部分 | [cli.py L470](../probes/cli.py#L470) · [cli.py L1096](../probes/cli.py#L1096) · [cli.py L406](../probes/cli.py#L406) | 正常、断流、终端取消和等待已测，缺 stdout 被关闭时的真实进程退出和重复派发核对 |
| [L417](rfcs/0006-host.md#L417) | 窄屏、中文宽字符、长输出与控制字符 | 部分 | [host/terminal.zig L511](../src/host/terminal.zig#L511) · [host/tool_report.zig L304](../src/host/tool_report.zig#L304) · [cli.py L986](../probes/cli.py#L986) | Unicode、控制符及终端恢复有覆盖，缺窄屏宽字符布局断言 |
| [L418](rfcs/0006-host.md#L418) | 跨多个 Step 的嵌入恢复 | 部分 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [embed.mjs L251](../probes/embed.mjs#L251) | 三端同一钩子恢复已测，缺跨摘要、多 Step 的三端模型窗口比较 |
| [L419](rfcs/0006-host.md#L419) | 指导受理、重复提交、注入分别发生在三次输出中 | 部分 | [thread/tests.zig L37](../src/thread/tests.zig#L37) · [thread/tests.zig L86](../src/thread/tests.zig#L86) · [storage/tests.zig L112](../src/storage/tests.zig#L112) | 去重和注入分测，缺展示层按 EntryId 的三次更新 |
| [L420](rfcs/0006-host.md#L420) | 查询原回执失败或输入过大 | 部分 | [acceptance.py L505](../probes/acceptance.py#L505) · [thread/tests.zig L216](../src/thread/tests.zig#L216) · [native/driver.zig L405](../src/native/driver.zig#L405) | 底层拒绝有直接断言，驱动将查询失败映射为 failed。缺高级驱动中两种失败都不影响原任务的联合断言 |
| [L421](rfcs/0006-host.md#L421) | 独立压缩期间提交输入，随后按原 CallId 取消压缩 | 已验证 | [thread/tests.zig L359](../src/thread/tests.zig#L359) · [thread/tests.zig L454](../src/thread/tests.zig#L454) | 按首个 ID 取消摘要，继续已受理的请求 |
| [L422](rfcs/0006-host.md#L422) | 首次发现与写入前检查分别在 Native、C 和 Wasm 上完成 | 已验证 | [embed.mjs L170](../probes/embed.mjs#L170) | 三端逐项比较初始和写入前发现 |
| [L423](rfcs/0006-host.md#L423) | 异步宿主分块读取与目录遍历，期间取消一个并行请求 | 部分 | [readers.zig L131](../probes/readers.zig#L131) · [kernel.zig L471](../probes/kernel.zig#L471) | 双向取消与 EOF 均只关闭目标操作，缺同一请求在不同块尺寸下的动作总数对照 |
| [L424](rfcs/0006-host.md#L424) | 开启两个工具钩子，分别驱动直接调用和脚本子调用 | 已验证 | [kernel.zig L1722](../probes/kernel.zig#L1722) · [embed.mjs L249](../probes/embed.mjs#L249) · [rfc_audit.py L129](../probes/rfc_audit.py#L129) | 直接及嵌套钩子的身份、参数和双通道补丁、失败与迟到回执均有断言 |
| [L425](rfcs/0006-host.md#L425) | 同一输入分别使用高级 API 与 step | 部分 | [kernel.zig L1973](../probes/kernel.zig#L1973) · [kernel.zig L2277](../probes/kernel.zig#L2277) · [embed.mjs L420](../probes/embed.mjs#L420) | 原生驱动已支持钩子与流，仍缺相同输入下 NativeDriver 与裸 step 全序列比对 |
| [L426](rfcs/0006-host.md#L426) | 空数组、仅事件、仅动作或交错的事件与动作 | 部分 | [embed.mjs L164](../probes/embed.mjs#L164) · [kernel.zig L2277](../probes/kernel.zig#L2277) · [browser.html L87](../probes/browser.html#L87) | 多宿主顺序、旧回调隔离及原生观察者重入分别覆盖，缺所有组合的一次性对照 |
