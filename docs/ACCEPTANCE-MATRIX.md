# 七份 RFC 逐项验收矩阵

在 [f261c70f](https://github.com/octoii-works/octoii/commit/f261c70f2da68b6c48e1e059e6630a58edd5a632) 基础上复验 MCP 交互、目录更新、共享资源与异步读取。每个原文链接指向当前 RFC 中的完整判据。组合场景仍有条件未测时标为部分，未验证行中的实现链接只供定位。判据、复测命令及优先级见[验收报告](ACCEPTANCE.md)。[初次矩阵](https://github.com/octoii-works/octoii/blob/65380dbaae0833df7f3cd501b6046badb2fc9255/docs/ACCEPTANCE-MATRIX.md)保留历史判断。

## RFC-0000

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L92](rfcs/0000-architecture.md#L92) | 直接与脚本编辑 | 已验证 | [embed.mjs L149](../probes/embed.mjs#L149) · [embed.mjs L677](../probes/embed.mjs#L677) | 三端同一组请求帧和工具参数逐项比较，Chrome 另与 C 逐帧对照 |
| [L93](rfcs/0000-architecture.md#L93) | 中断后继续原编辑 | 已验证 | [embed.mjs L253](../probes/embed.mjs#L253) · [embed.mjs L279](../probes/embed.mjs#L279) | 固定编辑前置 Ticket，恢复前替换文件，直接和脚本路径各只编辑一次 |
| [L94](rfcs/0000-architecture.md#L94) | 目标消失、歧义、无关行变化 | 已验证 | [embed.mjs L139](../probes/embed.mjs#L139) · [embed.mjs L296](../probes/embed.mjs#L296) | 目标片段消失、歧义及无关行保留均有断言。未执行 Shell 的说明由固定回复提供 |
| [L102](rfcs/0000-architecture.md#L102) | 无 Store 的虚拟工作区，首次对话后进入子目录 | 已验证 | [hook_recovery.py L468](../probes/hook_recovery.py#L468) | 无 Store 的只读宿主先发现根指令和技能索引，下一轮读取子目录并追加规则，模型仅见实际工具配对 |
| [L103](rfcs/0000-architecture.md#L103) | 输入回执不在内存，查询期间收到相同 RequestId | 已验证 | [rfc_audit.py L299](../probes/rfc_audit.py#L299) · [acceptance.py L511](../probes/acceptance.py#L511) | 第二条在查找中返回 Busy，由宿主排队重投。两次命中同一回执，状态和历史不变，失败单独验证 |
| [L104](rfcs/0000-architecture.md#L104) | 工具批次 A、B 执行时收到指导，B 的结果先提交后重启 | 已验证 | [kernel.zig L1329](../probes/kernel.zig#L1329) | 已提交 B、补 A，指导和声明顺序均核对 |
| [L105](rfcs/0000-architecture.md#L105) | 脚本子调用改参后执行，宿主再转换程序值 | 已验证 | [embed.mjs L248](../probes/embed.mjs#L248) · [embed.mjs L276](../probes/embed.mjs#L276) · [kernel.zig L1973](../probes/kernel.zig#L1973) | 子调用最终参数、恢复后程序值及实际派发次数一致 |
| [L106](rfcs/0000-architecture.md#L106) | 工具真实结果落盘后、输出转换前退出 | 已验证 | [kernel.zig L370](../probes/kernel.zig#L370) | 仅恢复转换，写入计数未增加 |
| [L107](rfcs/0000-architecture.md#L107) | 工具钩子恢复后，原工具暂时离线，随后被明确停用 | 已验证 | [hook_recovery.py L218](../probes/hook_recovery.py#L218) | 原前置钩子在离线时连续恢复两次，保持 Ticket。停用后迟到的钩子、结果和恢复绑定请求均不派发 |
| [L108](rfcs/0000-architecture.md#L108) | 独立压缩期间提交 A、B，A 的回执丢失后重启 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L543](../probes/acceptance.py#L543) · [storage/tests.zig L597](../src/storage/tests.zig#L597) | 核实丢失的确认，恢复后重投 A 得原回执，A、B 各一次，不再发独立摘要 |
| [L109](rfcs/0000-architecture.md#L109) | 压缩后修改配置、重启、发起首次对话请求 | 已验证 | [recovery_tests.zig L170](../src/storage/recovery_tests.zig#L170) | 压缩后更新推理偏好并重启，使用新目录提交完整声明，模型派发前再次中断后沿用同一截止点和偏好 |
| [L110](rfcs/0000-architecture.md#L110) | 压缩中追加指导并切换到更小的模型 | 已验证 | [acceptance.py L543](../probes/acceptance.py#L543) · [acceptance.py L496](../probes/acceptance.py#L496) · [thread/tests.zig L542](../src/thread/tests.zig#L542) | 退避期间受理两条输入并切到小模型，旧候选失效，原任务与指导进入新请求 |
| [L111](rfcs/0000-architecture.md#L111) | 提交确认丢失时 CLI 必须退出 | 已验证 | [publication.zig L34](../probes/publication.zig#L34) · [publication.py L60](../probes/publication.py#L60) · [kernel.zig L3272](../probes/kernel.zig#L3272) | 原生 CLI 在改名后丢失确认。核实成功时只写一次，失败时普通、JSON 和终端模式均以 2 退出，没有工具派发或续跑承诺。另测错误 Ticket、错误回执和冲突 |
| [L112](rfcs/0000-architecture.md#L112) | 取消前 Shell 已派发，恢复时无可靠回执 | 已验证 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [kernel.zig L514](../probes/kernel.zig#L514) | 命令仅派发一次，取消后连续两次打开，首次收尾为 interrupted 和 cancelled，迟到结果无效 |

## RFC-0001

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L229](rfcs/0001-thread.md#L229) | 流式输出最后一个分片之后、结束判定之前追加输入，仍在本 Turn 处理一次 | 已验证 | [thread/tests.zig L86](../src/thread/tests.zig#L86) · [kernel.zig L2277](../probes/kernel.zig#L2277) | 最后一段追加输入，在下一请求中出现一次 |
| [L230](rfcs/0001-thread.md#L230) | 同一事件序列在内存宿主下两次运行，得到同序的 CallId、参数及终态 | 已验证 | [rfc_audit.py L171](../probes/rfc_audit.py#L171) | 两个独立内存实例逐项比较读取请求、参数、Ticket 和终态 |
| [L231](rfcs/0001-thread.md#L231) | 取消 A 后启动 B，再收到 A 的结果或取消请求，B 保持不变 | 已验证 | [acceptance.py L342](../probes/acceptance.py#L342) | 旧钩子回执和旧取消都不影响 B |
| [L232](rfcs/0001-thread.md#L232) | 改参沿用同一 Ticket | 已验证 | [rfc_audit.py L138](../probes/rfc_audit.py#L138) · [embed.mjs L254](../probes/embed.mjs#L254) | 同一 Ticket 改参，错阶段、父子互换和迟到回执均无输出 |
| [L233](rfcs/0001-thread.md#L233) | 工具停用与前置钩子交错时，旧回执不能触发已经停用的工具 | 已验证 | [kernel.zig L1151](../probes/kernel.zig#L1151) | 子工具撤销后原回执不能触发派发 |
| [L234](rfcs/0001-thread.md#L234) | 输入回执丢失并跨压缩重启，使用相同 RequestId 重发得到原 Receipt，内容变化时报冲突 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 重启后旧键相同内容命中，不同内容冲突 |
| [L235](rfcs/0001-thread.md#L235) | 首次发现尚未完成时不返回受理成功 | 已验证 | [rfc_audit.py L53](../probes/rfc_audit.py#L53) | 初次发现未结束时无受理，重投只返回原回执 |
| [L236](rfcs/0001-thread.md#L236) | 同键异内容和回执查询失败各返回一次 input_rejected | 已验证 | [acceptance.py L511](../probes/acceptance.py#L511) · [rfc_audit.py L53](../probes/rfc_audit.py#L53) · [kernel.zig L2277](../probes/kernel.zig#L2277) | 查询失败与内容冲突分别拒绝，确认丢失核实后仅一次受理 |
| [L237](rfcs/0001-thread.md#L237) | 独立压缩退避期间受理第一条新输入，分块或重试后用首次 CallId 取消压缩 | 已验证 | [acceptance.py L543](../probes/acceptance.py#L543) | 原摘要退避中启动任务，按首个 CallId 取消，重复取消无效 |
| [L238](rfcs/0001-thread.md#L238) | 结束提交尚未确认时到达新输入，确认后只创建一个新 Turn | 已验证 | [rfc_audit.py L499](../probes/rfc_audit.py#L499) | 结束提交待确认时收到 Busy，宿主排队重投一次。确认前后重复投递均不重复启动轮次或派发模型 |
| [L239](rfcs/0001-thread.md#L239) | 模型请求进行中受理指导，工具结果写入历史后注入 | 已验证 | [recovery_tests.zig L324](../src/storage/recovery_tests.zig#L324) | 请求在途时接受指导，确认工具结果在指导之前。压缩、恢复、分叉和重开子端后仍按原物理顺序投影 |
| [L240](rfcs/0001-thread.md#L240) | 压缩期间追加两条指导，下一次请求按顺序各包含一次 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L543](../probes/acceptance.py#L543) | 两条输入只进入对话，恢复后原样重试，历史没有重复 RequestId |
| [L241](rfcs/0001-thread.md#L241) | 两个读取逆序完成，分别在第一个结果提交前后重启 | 已验证 | [rfc_audit.py L525](../probes/rfc_audit.py#L525) | 在第二个读取结果首次入状态的提交前后分别重启，未发布时只重试未提交调用，已发布时只重试第一项。过期回送无效，历史与请求按声明顺序配对 |
| [L242](rfcs/0001-thread.md#L242) | 外部调用已生效但回执丢失时取消并重启 | 已验证 | [hook_recovery.py L168](../probes/hook_recovery.py#L168) · [script.zig L193](../src/thread/script.zig#L193) | stdio MCP 已写入计数后丢回执。取消并重启时父工具只提交一次 interrupted，轮次 cancelled，迟到结果和再次重启无效 |
| [L243](rfcs/0001-thread.md#L243) | 在构建候选状态和 Output 切片的各分配点注入失败，验证上一状态仍可用，宿主未收到部分事件或动作 | 已验证 | [allocation_tests.zig L155](../src/thread/allocation_tests.zig#L155) · [embedding.zig L239](../src/embedding.zig#L239) · [tests.zig L190](../src/thread/tests.zig#L190) · [tests.zig L347](../src/storage/tests.zig#L347) | 并行读与后置转换、持久化和内存脚本逐分配点失败后重投，完整事件、动作、提交及附件字节与正常路径一致。另测取消、恢复和嵌入层两处分配失败 |
| [L244](rfcs/0001-thread.md#L244) | 同一提交先报告未知、再核实成功并收到迟到确认，只有一次 committed，且先于依赖它的终态和动作 | 已验证 | [kernel.zig L125](../probes/kernel.zig#L125) · [storage/tests.zig L74](../src/storage/tests.zig#L74) | 未知结果先核实，再发布终态，重复回执不推进 |
| [L245](rfcs/0001-thread.md#L245) | 仅改变 Execution 或配置的提交产生空 entries 通知 | 已验证 | [recovery_tests.zig L541](../src/storage/recovery_tests.zig#L541) | 配置和读取中间状态仅发布空 entries。连续压缩核对新增用量和摘要，换段后重复确认无动作，恢复无事件且累计值相同 |
| [L246](rfcs/0001-thread.md#L246) | 流式增量可只产生 Event | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [embed.mjs L164](../probes/embed.mjs#L164) · [thread/tests.zig L638](../src/thread/tests.zig#L638) | 流增量有序，观察者直接重入被拒绝，入队的输入只提交一次 |
| [L247](rfcs/0001-thread.md#L247) | 同一 prompt 的提交确认重复到达时只发一次 input_accepted | 已验证 | [storage/tests.zig L48](../src/storage/tests.zig#L48) · [thread/tests.zig L37](../src/thread/tests.zig#L37) · [kernel.zig L125](../probes/kernel.zig#L125) | 重复确认与显式重投的不同语义已覆盖 |

## RFC-0002

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L220](rfcs/0002-model.md#L220) | 逐字节切分包含中文的响应，再将多个事件合并投递 | 已验证 | [tests.zig L372](../src/model/tests.zig#L372) | 逐字节、17 字节、263 字节和整帧投递，逐块比对终态内容及用量 |
| [L221](rfcs/0002-model.md#L221) | 同一消息的两个文本块与另一位置的参数增量交错 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) | 两个文本块及交错参数按位置收束 |
| [L222](rfcs/0002-model.md#L222) | 两次调用缺失或共用供应商 ID，后一个先完成 | 已验证 | [kernel.zig L2855](../probes/kernel.zig#L2855) | 三协议均测试重复及缺失 ID。逆序交付后仍按独立 CallId 配对，发送顺序与类型化 Provider 一致 |
| [L223](rfcs/0002-model.md#L223) | 已收到参数完成和 Item 完成，随后断流或报告截断 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) · [thread/tests.zig L146](../src/thread/tests.zig#L146) | 缺终态或不完整快照未进入工具派发 |
| [L224](rfcs/0002-model.md#L224) | 未开始的增量、冲突快照或超限位置 | 已验证 | [model/tests.zig L88](../src/model/tests.zig#L88) · [thread/tests.zig L146](../src/thread/tests.zig#L146) · [thread/tests.zig L236](../src/thread/tests.zig#L236) | 顺序错误、快照冲突和有界状态机 |
| [L225](rfcs/0002-model.md#L225) | 第一次尝试断流，重试中收到旧终态；新终态重复投递 | 已验证 | [rfc_audit.py L115](../probes/rfc_audit.py#L115) | 已组装参数后以网络失败结束。旧终态和新终态重投无动作，只有新参数派发一次 |
| [L226](rfcs/0002-model.md#L226) | 响应已提交，首个工具尚未执行时重启 | 已验证 | [embed.mjs L254](../probes/embed.mjs#L254) · [kernel.zig L370](../probes/kernel.zig#L370) | 编辑前置钩子和写入确认后恢复均不重发模型请求 |
| [L227](rfcs/0002-model.md#L227) | A 调用工具后切换 B 再回到 A | 已验证 | [rfc_audit.py L342](../probes/rfc_audit.py#L342) · [continuation.zig L17](../src/thread/continuation.zig#L17) | 流式和快照响应均保存来源绑定的 providerData。B 的小窗口预算、普通事件和摘要排除私有字段，切回 A 后取回原值，历史前缀不变 |
| [L228](rfcs/0002-model.md#L228) | reasoning 缺省、off 和不支持的等级 | 已验证 | [tests.zig L428](../src/model/tests.zig#L428) | 逐协议逐等级验证。缺省不传参数，支持选择的 Responses 和 Completions 将 off 编码为 none，未声明能力及 Messages 显式设置返回能力错误 |
| [L229](rfcs/0002-model.md#L229) | SDK 请求上限高于已知模型上限 | 已验证 | [kernel.zig L2835](../probes/kernel.zig#L2835) · [tests.zig L428](../src/model/tests.zig#L428) | 初始化和切换时拒绝请求超过已声明最大值，恰等于上限可派发。另测三协议编码前拒绝超限 |
| [L230](rfcs/0002-model.md#L230) | SDK 指定 maxOutputTokens 后修改配置并恢复 | 已验证 | [acceptance.py L284](../probes/acceptance.py#L284) · [storage/tests.zig L458](../src/storage/tests.zig#L458) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 已提交请求保留显式上限和推理参数，新偏好仅影响下一请求 |
| [L231](rfcs/0002-model.md#L231) | 压缩后首次对话请求前更换工具集，保留区间内仍有旧 system 差量 | 已验证 | [recovery_tests.zig L170](../src/storage/recovery_tests.zig#L170) | 保留区间仍含旧目录差量。更换外部工具目录后只注入新目录，下一轮声明未变时不再追加 |
| [L232](rfcs/0002-model.md#L232) | 基线随请求发布后、模型派发前中断 | 已验证 | [recovery_tests.zig L170](../src/storage/recovery_tests.zig#L170) | 只写入首次请求和完整系统声明，未派发模型即重启。重试保留 cutoff 与工具目录，不再写入系统记录 |
| [L233](rfcs/0002-model.md#L233) | 在请求中途修改模型，随后发生原样重试 | 已验证 | [thread/tests.zig L508](../src/thread/tests.zig#L508) · [thread/tests.zig L259](../src/thread/tests.zig#L259) | 退避期间选择新模型，原重试沿用旧模型 |
| [L234](rfcs/0002-model.md#L234) | 完整输入 10000，缓存读 8000、写 0，输出 1500 含推理 500 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) · [context.zig L209](../src/context.zig#L209) · [native/http.zig L71](../src/native/http.zig#L71) | 缓存扣除、四项合计及 0.022 USD 向量 |
| [L235](rfcs/0002-model.md#L235) | 同一用量实报 0 USD，或无实报且缺缓存读单价 | 已验证 | [kernel.zig L2442](../probes/kernel.zig#L2442) · [model/tests.zig L190](../src/model/tests.zig#L190) | 缓存读缺价返回未知，实报零覆盖估价 |
| [L236](rfcs/0002-model.md#L236) | 连续临时失败，使用默认策略 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) · [thread/tests.zig L259](../src/thread/tests.zig#L259) | 五次默认延迟和停止条件 |
| [L237](rfcs/0002-model.md#L237) | 首次限流分别要求等待 10 秒和 61 秒 | 已验证 | [model/tests.zig L190](../src/model/tests.zig#L190) | 十秒与六十一秒边界 |
| [L238](rfcs/0002-model.md#L238) | 429 表示配额耗尽，或 SDK 将 maxRetries 设为 0 后断流 | 已验证 | [rfc_audit.py L104](../probes/rfc_audit.py#L104) · [model/tests.zig L190](../src/model/tests.zig#L190) | 零重试网络错误与配额失败保留用量，不发工具或计时器。另有 429 分类断言 |
| [L239](rfcs/0002-model.md#L239) | 首次尝试失败后同一 CallId 重试成功 | 已验证 | [rfc_audit.py L317](../probes/rfc_audit.py#L317) · [storage/tests.zig L413](../src/storage/tests.zig#L413) | 同 CallId 失败后成功，分记 10 和 20，恢复累计输入 30 |
| [L240](rfcs/0002-model.md#L240) | 收到累计用量 10、20 和最终值 20 | 已验证 | [tests.zig L397](../src/model/tests.zig#L397) | Responses 的 10、20、20 累计消息按字段覆盖，最终尝试只记 20，缺失输出与总量仍为空 |
| [L241](rfcs/0002-model.md#L241) | messages 同批两个 tool_use，结果逆序返回且有新指导 | 已验证 | [kernel.zig L2855](../probes/kernel.zig#L2855) | 两个 tool_use 逆序完成并追加指导。请求中两个 tool_result 按声明顺序位于指导之前，历史仅有原任务和指导两条用户消息 |
| [L242](rfcs/0002-model.md#L242) | messages 参数跨多个 SSE 事件，块完成后断流、报错或 max_tokens 截断 | 已验证 | [kernel.zig L2943](../probes/kernel.zig#L2943) · [messages_retry.py L15](../probes/messages_retry.py#L15) | 分片参数闭合后模拟断流、流内错误及截断，均无钩子或工具。完整 message_stop 仅放行一次，用真实 Shell 计数交叉验证 |
| [L243](rfcs/0002-model.md#L243) | messages 缺省输出上限并在重试前更改配置 | 已验证 | [messages_retry.py L80](../probes/messages_retry.py#L80) | 退避期间终止 CLI 并更换默认模型。重启重发请求字节完全相同，max_tokens 保持 2048，后一轮变为 4096。两次尝试计入缓存读写各一次 |
| [L244](rfcs/0002-model.md#L244) | 内存 Provider 与内置协议返回等价的固定响应 | 已验证 | [kernel.zig L2855](../probes/kernel.zig#L2855) | 内存 Provider 和三协议各自解码两个工具调用，逐项核对名称、路径、顺序以及下一次 Messages 请求字节 |
| [L245](rfcs/0002-model.md#L245) | 同一 Provider 下两个模型的窗口与模态不同 | 已验证 | [tests.zig L458](../src/model/tests.zig#L458) | 同一 Provider 小模型、大模型、再切回小模型。分别核对输出容量、长输入及真实 PNG 的可用性 |
| [L246](rfcs/0002-model.md#L246) | 同名服务更换端点后恢复请求 | 已验证 | [rfc_audit.py L342](../probes/rfc_audit.py#L342) · [messages_retry.py L107](../probes/messages_retry.py#L107) · [credentials.zig L71](../probes/credentials.zig#L71) | 同名服务更换端点后不发请求且状态字节不变。独立验证来源不匹配时不交付私有字段，凭据源未被查询 |
| [L247](rfcs/0002-model.md#L247) | 内置 HTTP、宿主替换传输和外部 Provider | 已验证 | [kernel.zig L2519](../probes/kernel.zig#L2519) | 本机 HTTP 与宿主传输的请求字节一致。三条路径均拒绝无参数写入、派发一次读取，调用配对、缓存、推理及费用一致，重复终态无效 |
| [L248](rfcs/0002-model.md#L248) | 同一 Provider 下只有一个模型指定 completions | 已验证 | [model/tests.zig L293](../src/model/tests.zig#L293) · [host/config.zig L284](../src/host/config.zig#L284) | 协议覆盖与缺省选择 |
| [L249](rfcs/0002-model.md#L249) | 离线加载只有 Provider 预设的安装 | 已验证 | [messages_retry.py L80](../probes/messages_retry.py#L80) · [tests.zig L293](../src/model/tests.zig#L293) | 临时 HOME 无配置时列出四个预设的标识、协议和地址，未创建 Thread。SDK 预设没有模型目录 |

## RFC-0003

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L664](rfcs/0003-tools.md#L664) | 只读 FileSystem，无 Shell | 已验证 | [hook_recovery.py L468](../probes/hook_recovery.py#L468) · [kernel.zig L502](../probes/kernel.zig#L502) | 只读虚拟环境既可发现指令又可读取文件。模型和脚本枚举均有 read、grep、glob，无 write、edit、shell |
| [L665](rfcs/0003-tools.md#L665) | 文件打开后改名，在原路径创建另一个文件 | 已验证 | [readers.zig L193](../probes/readers.zig#L193) | 原句柄仍读到旧字节，新句柄读到替换内容 |
| [L666](rfcs/0003-tools.md#L666) | 底层多次短读、跨块 UTF-8、末尾与越界偏移 | 已验证 | [readers.zig L193](../probes/readers.zig#L193) · [kernel.zig L471](../probes/kernel.zig#L471) | 短读、UTF-8 跨块、越过末尾和偏移加法溢出都有断言 |
| [L667](rfcs/0003-tools.md#L667) | 空目录、大目录、重复使用名称缓冲区 | 已验证 | [readers.zig L593](../probes/readers.zig#L593) | 空目录首次 next 返回 null。1025 项倒序生成且反复改写同一缓冲区，六页逐项核对排序、数量与唯一性 |
| [L668](rfcs/0003-tools.md#L668) | 符号链接指向文件、目录或缺失目标 | 已验证 | [readers.zig L193](../probes/readers.zig#L193) | 文件、目录和悬空链接均报告 symlink，打开跟随目标，悬空时 FileNotFound |
| [L669](rfcs/0003-tools.md#L669) | 文件与目录读取中取消、发生错误或提前达到预算 | 已验证 | [readers.zig L134](../probes/readers.zig#L134) · [readers.zig L626](../probes/readers.zig#L626) | 取消、第二次读取时发生 I/O 错误、文件提前满足行数上限和目录超出扫描预算时，每个打开的 Reader 都只关闭一次。错误没有转成正常末尾 |
| [L670](rfcs/0003-tools.md#L670) | POSIX 宿主操作 Windows 目标，Windows 宿主操作 POSIX 目标 | 已验证 | [builtin_tools.py L24](../probes/builtin_tools.py#L24) · [builtin_tools.py L41](../probes/builtin_tools.py#L41) · [readers.zig L532](../probes/readers.zig#L532) | 在 macOS 和 [Windows CI](https://github.com/octoii-works/octoii/actions/runs/52548790624/job/162585351419) 上分别操作 POSIX 和 Windows 风格的内存目标，核对盘符、UNC、相对路径、分隔符和目录边界 |
| [L671](rfcs/0003-tools.md#L671) | 路径含 `~`、`$HOME` 或符号链接后的 `..` | 已验证 | [readers.zig L193](../probes/readers.zig#L193) · [kernel.zig L2110](../probes/kernel.zig#L2110) | 验证 home 展开、缺少 home、变量字面量及链接后父目录的真实访问 |
| [L672](rfcs/0003-tools.md#L672) | 并发创建大小写别名，同时有普通 edit | 已验证 | [readers.zig L291](../probes/readers.zig#L291) | 模拟不区分大小写的后端。首次创建阻塞时发起别名创建和已有文件编辑，核对共享锁、互斥回调和最终内容 |
| [L673](rfcs/0003-tools.md#L673) | 两个 ExecutionEnv 使用同一文件系统的不同 cwd，经别名修改同一文件 | 已验证 | [readers.zig L670](../probes/readers.zig#L670) | 两个 cwd 通过 target 和 ../target 进入同一文件。暂停第一次编辑后，独立命名空间先完成，同一文件上的第二次编辑在解锁后保留两处变更 |
| [L674](rfcs/0003-tools.md#L674) | 新文件位于缺失的多级目录 | 已验证 | [readers.zig L193](../probes/readers.zig#L193) | 新建多级父目录并写入，再次打开逐字节核对 |
| [L675](rfcs/0003-tools.md#L675) | read 遇到超限单行后还有正文 | 已验证 | [readers.zig L495](../probes/readers.zig#L495) · [kernel.zig L471](../probes/kernel.zig#L471) | 超长行位于首行、中间和末尾，测试无换行、LF 与 CRLF。核对省略字节数、空正文和下一行偏移，末页没有 nextOffset |
| [L676](rfcs/0003-tools.md#L676) | grep、glob 提前达到字节上限 | 已验证 | [readers.zig L245](../probes/readers.zig#L245) | 140 个长路径，条数上限为 200，按 nextOffset 逐页核对排序、无遗漏和无重复 |
| [L677](rfcs/0003-tools.md#L677) | grep 返回超长匹配行且无后续结果 | 已验证 | [rfc_audit.py L242](../probes/rfc_audit.py#L242) · [search.zig L91](../src/tools/search.zig#L91) | 四种字符宽度的长行末尾均保留完整命中，预览不超过 512 字节，末页无继续偏移 |
| [L678](rfcs/0003-tools.md#L678) | 直接和脚本 edit 以不同顺序替换两处相邻原文 | 已验证 | [kernel.zig L3472](../probes/kernel.zig#L3472) | 两种入口均测试原序与反序。两处相邻原文的替换结果逐字节一致，计数器确认每批一次实际写入 |
| [L679](rfcs/0003-tools.md#L679) | UTF-8 BOM 与 CRLF 文件用 LF 匹配首段 | 已验证 | [kernel.zig L201](../probes/kernel.zig#L201) · [kernel.zig L206](../probes/kernel.zig#L206) | 同一向量验证 BOM、换行及末行 |
| [L680](rfcs/0003-tools.md#L680) | 同一批次分别编辑混合换行文件中的 LF 行和 CRLF 行 | 已验证 | [kernel.zig L3472](../probes/kernel.zig#L3472) | 分别替换带结束符和不带结束符的片段。新增行沿用目标行的局部风格，末行使用前一行的 CRLF，保留 BOM 和无尾换行状态 |
| [L681](rfcs/0003-tools.md#L681) | 两处候选仅换行风格不同，或 old 的缩进不符 | 已验证 | [kernel.zig L3498](../probes/kernel.zig#L3498) | 仅换行风格不同的两处命中报告 edits[1] 及匹配数 2。缩进不符报告同一下标未找到，均无写入 |
| [L682](rfcs/0003-tools.md#L682) | 空数组、顶层 old/new、重复或重叠匹配、仅在替换后才能匹配 | 已验证 | [kernel.zig L3498](../probes/kernel.zig#L3498) | 空数组、顶层 old/new、同一位置重复、逆序重叠和仅匹配替换结果均失败。工具实现、模型直调和脚本路径核对原文件与零写入 |
| [L683](rfcs/0003-tools.md#L683) | 仅通过 grep 获取唯一目标片段，执行 edit 前其他行被修改 | 已验证 | [kernel.zig L3540](../probes/kernel.zig#L3540) | 从唯一 grep 命中构造 edit 参数。外部改写首行并插入新行后，未调用 read 即成功替换，新增行保留 |
| [L684](rfcs/0003-tools.md#L684) | write 使用相同路径先后写入两次 | 已验证 | [readers.zig L193](../probes/readers.zig#L193) | 同一路径先写 prior 再写 x，无旧尾 |
| [L685](rfcs/0003-tools.md#L685) | 基线不变，同一非空命名空间增加工具、改变 Schema 或调整注册顺序 | 已验证 | [rfc_audit.py L415](../probes/rfc_audit.py#L415) · [rfc_audit.py L452](../probes/rfc_audit.py#L452) | 可见说明不变时，重排、Schema 修改和增删不追加声明，重放看到原签名，下一次脚本可查到新增工具和新签名 |
| [L686](rfcs/0003-tools.md#L686) | 新增命名空间、修改其描述或移除最后一个可见工具 | 已验证 | [rfc_audit.py L415](../probes/rfc_audit.py#L415) · [catalog.zig L82](../src/codemode/catalog.zig#L82) | 命名空间增删和描述变更只更新 codemode，同描述的增删、重排和 Schema 更新无额外声明，外部工具未暴露 |
| [L687](rfcs/0003-tools.md#L687) | 禁用 execute 或构造摘要请求 | 已验证 | [hook_recovery.py L423](../probes/hook_recovery.py#L423) | 有外部目录时对照普通请求、摘要请求及停用 execute 的新请求，后两者均无工具和 Code Mode 区块 |
| [L688](rfcs/0003-tools.md#L688) | 按完整名称查询，另有同名片段出现在其他描述中 | 已验证 | [acceptance.py L650](../probes/acceptance.py#L650) | 精确名称优先且包含路径、描述、签名，无工具派发 |
| [L689](rfcs/0003-tools.md#L689) | 按命名空间分页后重放，宿主已增加新工具 | 已验证 | [rfc_audit.py L415](../probes/rfc_audit.py#L415) · [rfc_audit.py L452](../probes/rfc_audit.py#L452) | 同命名空间增加排序更靠前的工具，重启后两页仍按原顺序且偏移正确，新脚本搜索到新目录 |
| [L690](rfcs/0003-tools.md#L690) | 两个 MCP 服务提供同一 URI，服务自身也有 read_resource 工具 | 已验证 | [cli.py L69](../probes/cli.py#L69) · [cli.py L1734](../probes/cli.py#L1734) | stdio、HTTP 两个服务同时提供同一 URI 和同名 read_resource 工具。分别核对通用资源入口、服务工具及两个列表方法的原始游标 |
| [L691](rfcs/0003-tools.md#L691) | 两个命名空间注册同名工具 | 已验证 | [hook_recovery.py L293](../probes/hook_recovery.py#L293) | 点号和动态属性分别调用两个 lookup，交换目录顺序后重启，钩子、派发与交付日志均保留原全名 |
| [L692](rfcs/0003-tools.md#L692) | 命名空间含连字符，工具原名含点 | 已验证 | [kernel.zig L1170](../probes/kernel.zig#L1170) | 含连字符与点的完整名称经括号调用并重放 |
| [L693](rfcs/0003-tools.md#L693) | 外部名称缺少命名空间或与内置入口冲突 | 已验证 | [kernel.zig L1015](../probes/kernel.zig#L1015) · [codemode/catalog.zig L27](../src/codemode/catalog.zig#L27) | 非法名称、重名、保留入口 |
| [L694](rfcs/0003-tools.md#L694) | 外部工具省略 executionMode 和 replay | 已验证 | [hook_recovery.py L311](../probes/hook_recovery.py#L311) | 缺省声明无法顶层调用。两个并发请求只派发一个，重启后第一项 interrupted，第二项随后执行 |
| [L695](rfcs/0003-tools.md#L695) | 前置钩子的 action 分别为 skip 和 failed | 已验证 | [acceptance.py L606](../probes/acceptance.py#L606) | 两个分支均无派发且诊断不同 |
| [L696](rfcs/0003-tools.md#L696) | 顶层直接调用外部工具或脚本递归 execute | 已验证 | [acceptance.py L673](../probes/acceptance.py#L673) · [acceptance.py L650](../probes/acceptance.py#L650) | 直接外部与递归脚本都失败，无子派发 |
| [L697](rfcs/0003-tools.md#L697) | 父 execute 已启动，子写入的前置钩子尚未返回，此时停用工具 | 已验证 | [acceptance.py L171](../probes/acceptance.py#L171) · [kernel.zig L2127](../probes/kernel.zig#L2127) | 子写入前停用，旧回执未派发，原生控制路径也覆盖撤销 |
| [L698](rfcs/0003-tools.md#L698) | 两个钩子均关闭，或只启用其中一个 | 已验证 | [acceptance.py L171](../probes/acceptance.py#L171) · [acceptance.py L693](../probes/acceptance.py#L693) · [embed.mjs L248](../probes/embed.mjs#L248) | 无钩子、单独前置、单独后置及父子双阶段均按调用身份交付 |
| [L699](rfcs/0003-tools.md#L699) | read 的 limit 为字符串，前置钩子修复为整数 | 已验证 | [acceptance.py L619](../probes/acceptance.py#L619) | 字符串数字修复后只派发一次，保留 Ticket |
| [L700](rfcs/0003-tools.md#L700) | 参数不是对象、超过资源上限或入口不可用 | 已验证 | [hook_recovery.py L423](../probes/hook_recovery.py#L423) · [rfc_audit.py L222](../probes/rfc_audit.py#L222) | 超限参数与合法调用同批时整批未派发，入口不可用时无钩子，非对象参数另有同批对照 |
| [L701](rfcs/0003-tools.md#L701) | 前置钩子替换写入路径，新目录存在未见指令 | 已验证 | [kernel.zig L581](../probes/kernel.zig#L581) · [kernel.zig L940](../probes/kernel.zig#L940) | 改参后的最终路径触发发现，新指令阻止写入 |
| [L702](rfcs/0003-tools.md#L702) | 改参后仍有非法字段或尝试更换工具 | 已验证 | [rfc_audit.py L222](../probes/rfc_audit.py#L222) · [kernel.zig L261](../probes/kernel.zig#L261) | 替换仍含未知字段时拒绝，不重新询问，成功改参复用原身份 |
| [L703](rfcs/0003-tools.md#L703) | 仅替换 structuredOutput，或仅替换 output | 已验证 | [rfc_audit.py L138](../probes/rfc_audit.py#L138) | 文本和结构化补丁分别生效，无结构化声明时脚本只取转换后的文本 |
| [L704](rfcs/0003-tools.md#L704) | 补丁省略 structuredOutput、显式置 null 或返回不合规值 | 已验证 | [hook_recovery.py L247](../probes/hook_recovery.py#L247) | 省略、显式 null、替换及超限分别核对交付值和拒绝，顶层超限保留真实状态与用量并隐藏原文 |
| [L705](rfcs/0003-tools.md#L705) | 后置转换失败或尝试修改 status、usage | 已验证 | [rfc_audit.py L222](../probes/rfc_audit.py#L222) · [acceptance.py L412](../probes/acceptance.py#L412) · [embed.mjs L254](../probes/embed.mjs#L254) | 禁止修改 status 或 usage，非法帧拒绝后可回送失败，保留真实状态且不交付原文 |
| [L706](rfcs/0003-tools.md#L706) | 读取 A 后等待编辑 B 的前置钩子，重启期间 A 改变且 B 的目标片段消失 | 已验证 | [embed.mjs L139](../probes/embed.mjs#L139) · [embed.mjs L254](../probes/embed.mjs#L254) | edit 前改变输入，脚本不重复读取，消失片段拒绝 |
| [L707](rfcs/0003-tools.md#L707) | 参数相同的两次调用，第二次执行前重启 | 已验证 | [hook_recovery.py L247](../probes/hook_recovery.py#L247) | 相同参数调用两次。第一项交付提交后重启，仅派发第二项，Ticket 独立且旧回送无效 |
| [L708](rfcs/0003-tools.md#L708) | 并行读取 B 已交付并提交，A 待决时重启 | 已验证 | [kernel.zig L840](../probes/kernel.zig#L840) · [codemode.zig L271](../src/codemode.zig#L271) | 已提交 B 先交付，重放后顺序和竞速结果保留 |
| [L709](rfcs/0003-tools.md#L709) | 交付读取结果的提交成功后、脚本处理该值前崩溃 | 已验证 | [kernel.zig L840](../probes/kernel.zig#L840) | B 的交付提交后直接销毁，恢复只重新派发 A |
| [L710](rfcs/0003-tools.md#L710) | 重放产生的调用数不同或绑定契约不兼容 | 已验证 | [kernel.zig L1027](../probes/kernel.zig#L1027) · [kernel.zig L1170](../probes/kernel.zig#L1170) | 真实脚本声明及契约漂移均阻止继续执行 |
| [L711](rfcs/0003-tools.md#L711) | 父结果与 Store 已提交但未返回模型时重启 | 已验证 | [hook_recovery.py L341](../probes/hook_recovery.py#L341) · [kernel.zig L2686](../probes/kernel.zig#L2686) | 提交 Store 和父结果后截断回执，重启直接派发模型，VM 未打开、写键未重复 |
| [L712](rfcs/0003-tools.md#L712) | execute 重放时遇到已提交意图但无结果的 write | 已验证 | [hook_recovery.py L234](../probes/hook_recovery.py#L234) | write 在途时重启，提交 interrupted 后再次重启，脚本只捕获一次拒绝且没有再次写入 |
| [L713](rfcs/0003-tools.md#L713) | 脚本捕获一次拒绝，随后正常返回 | 已验证 | [kernel.zig L914](../probes/kernel.zig#L914) | 已捕获拒绝并正常返回脚本结果 |
| [L714](rfcs/0003-tools.md#L714) | 图文交替、日志穿插并显式返回 | 已验证 | [code_mode.py L56](../probes/code_mode.py#L56) | 两组图文、交错日志与显式返回按顺序交付，日志只在末尾出现一次。开关子调用进度后逐项比较完整结果 |
| [L715](rfcs/0003-tools.md#L715) | 输出文本和图片后抛错 | 已验证 | [code_mode.py L56](../probes/code_mode.py#L56) | 在实际交付确认后重建进程，恢复后脚本抛错。已有图文保留，诊断可见，Store 不发布。再次重启只见一条结果、一次子调用 |
| [L716](rfcs/0003-tools.md#L716) | 文本超限且完整文件保存失败 | 已验证 | [acceptance.py L676](../probes/acceptance.py#L676) · [kernel.zig L1919](../probes/kernel.zig#L1919) | 保存失败保留首尾和必要附件，删除无效路径 |
| [L717](rfcs/0003-tools.md#L717) | 同一脚本覆盖、删除、保存 null 并修改读取副本 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) | 固定键序、显式 null、删除及副本隔离 |
| [L718](rfcs/0003-tools.md#L718) | 超出容量后捕获错误，或脚本写入后未捕获异常 | 已验证 | [codemode.zig L315](../src/codemode.zig#L315) · [kernel.zig L786](../probes/kernel.zig#L786) | 捕获超限保留旧值，未捕获失败丢弃本轮写入 |
| [L719](rfcs/0003-tools.md#L719) | 脚本返回 null、undefined 或循环引用 | 已验证 | [acceptance.py L650](../probes/acceptance.py#L650) | null、undefined、循环对象三种返回 |
| [L720](rfcs/0003-tools.md#L720) | 直接与脚本调用省略 timeout，模拟运行超过 10 分钟 | 已验证 | [kernel.zig L2478](../probes/kernel.zig#L2478) · [long_shell.py L15](../probes/long_shell.py#L15) | 两条路径均传递空截止时间，接受模拟耗时 601 秒的结果。真实 PTY 超过十分钟仍运行，取消后各返回一次终态 |
| [L721](rfcs/0003-tools.md#L721) | 指定 timeout，命令持续输出或提前关闭管道 | 已验证 | [native/shell.zig L241](../src/native/shell.zig#L241) | 持续写入和提前关闭两个管道的真实子进程均在截止后报告超时，保留已有输出，检查原 PID 已回收 |
| [L722](rfcs/0003-tools.md#L722) | argv 参数包含空格和通配符 | 已验证 | [kernel.zig L412](../probes/kernel.zig#L412) | argv 原样保留空格与通配符 |
| [L723](rfcs/0003-tools.md#L723) | 覆盖、删除、设空和关闭继承 | 已验证 | [native/shell.zig L273](../src/native/shell.zig#L273) | 两种继承模式均实测覆盖、删除和空字符串，核对默认值与下一次调用的环境 |
| [L724](rfcs/0003-tools.md#L724) | 远端超量输出，进度消费者阻塞 | 已验证 | [tools/shell_tests.zig L69](../src/tools/shell_tests.zig#L69) · [tools.zig L145](../src/tools.zig#L145) · [cli.py L827](../probes/cli.py#L827) | 远端模拟宿主在进度阻塞时捕获 240011 字节，目标 read 和 grep 能读回首尾。缺失、拒读、长度或尾部不符、保存失败都隐藏路径。分叉保留实际行范围 |
| [L725](rfcs/0003-tools.md#L725) | 日志写满或后代持有输出管道 | 已验证 | [native/shell.zig L315](../src/native/shell.zig#L315) · [env/output.zig L192](../src/env/output.zig#L192) | 注入磁盘写满或让后代继续持有管道，保留退出码 7 与尾行，报告具体错误，限时回收残缺日志。同名替换文件保留 |
| [L726](rfcs/0003-tools.md#L726) | 自然退出和取消竞争 | 已验证 | [shell.zig L204](../src/native/shell.zig#L204) · [kernel.zig L2478](../probes/kernel.zig#L2478) | 四次在进程退出但管道仍未关闭时发起取消，按已有退出码 7 返回，保留输出。另验证重复投递工具结果无效 |
| [L727](rfcs/0003-tools.md#L727) | 指定 cwd 后再省略 cwd | 已验证 | [kernel.zig L2450](../probes/kernel.zig#L2450) | 第一次在子目录设置并导出变量，第二次省略 cwd 后回到原目录且无遗留变量 |
| [L728](rfcs/0003-tools.md#L728) | shell 已派发，结果提交前终止实例 | 已验证 | [kernel.zig L514](../probes/kernel.zig#L514) | 已提交 Shell 意图不重复派发，按中断配对 |
| [L729](rfcs/0003-tools.md#L729) | 同名工具契约不兼容、参数漂移或重放 Blob 缺失 | 已验证 | [code_mode.py L150](../probes/code_mode.py#L150) · [kernel.zig L1027](../probes/kernel.zig#L1027) · [kernel.zig L3219](../probes/kernel.zig#L3219) | 变更同名工具输入或输出契约后不派发，脚本得到 interrupted。另有参数漂移、交付日志独占的图片丢失及补回后的恢复对照 |
| [L730](rfcs/0003-tools.md#L730) | 脚本提前返回或等待永远无法完成的 Promise | 已验证 | [kernel.zig L974](../probes/kernel.zig#L974) · [codemode.zig L302](../src/codemode.zig#L302) | 脱离调用被取消，未决 Promise 不空转 |
| [L731](rfcs/0003-tools.md#L731) | 计算预算充足时连续等待 2000 个已解决的 Promise | 已验证 | [acceptance.py L650](../probes/acceptance.py#L650) | 2000 次已完成 Promise 同次返回，无 timer |
| [L732](rfcs/0003-tools.md#L732) | 主 Promise 永远待决且没有子调用 | 已验证 | [codemode.zig L302](../src/codemode.zig#L302) | 无法推进的 Promise 给出失败并释放 VM |
| [L733](rfcs/0003-tools.md#L733) | 100 个独立 read 并行提交 | 已验证 | [rfc_audit.py L199](../probes/rfc_audit.py#L199) | 逆序取出在途请求，100 个路径各执行一次，峰值 8，Promise.all 按原序交付 |
| [L734](rfcs/0003-tools.md#L734) | 长时间等待子调用后恢复 | 已验证 | [code_mode.py L104](../probes/code_mode.py#L104) · [kernel.zig L1102](../probes/kernel.zig#L1102) | 推进宿主时钟 24 小时，分别保持 VM 和重启。两段各 8000 次 await 均完成，改成每段 20000 次则第二段均触发 ScriptLimit |
| [L735](rfcs/0003-tools.md#L735) | 无限循环、微任务持续增长、内存耗尽或日志过量 | 已验证 | [code_mode.py L126](../probes/code_mode.py#L126) · [codemode.zig L302](../src/codemode.zig#L302) | 同步死循环、持续微任务、堆内存和日志超量分别触发失败。相同分配循环在 48 MiB 正常，尝试 90 MiB 时失败。下一次 execute 可用，未提交的键未保留，重启不重复结果 |
| [L736](rfcs/0003-tools.md#L736) | shell 非零退出且返回合规结构化值 | 已验证 | [hook_recovery.py L384](../probes/hook_recovery.py#L384) · [kernel.zig L412](../probes/kernel.zig#L412) | Shell 返回非零退出码和结构化值，记录 failed。重启后脚本取到退出码 7，诊断未混入值 |
| [L737](rfcs/0003-tools.md#L737) | 外部定义与内置工具重名 | 已验证 | [kernel.zig L1015](../probes/kernel.zig#L1015) | 注册碰撞被拒绝 |
| [L738](rfcs/0003-tools.md#L738) | 同一内置工具经直接调用与脚本调用 | 已验证 | [builtin_tools.py L83](../probes/builtin_tools.py#L83) · [builtin_tools.py L111](../probes/builtin_tools.py#L111) · [native.zig L8](../probes/native.zig#L8) | 六个内置工具逐项比较无效入参、两次并发请求的派发数、返回声明、实际结构化值及变更结果。冷启动后仅安全读取尝试递增，写入、编辑与 Shell 均中断，旧回执无效 |
| [L739](rfcs/0003-tools.md#L739) | 并发工具声明 unsafe，恢复时改为 safe | 已验证 | [hook_recovery.py L408](../probes/hook_recovery.py#L408) | 同批并发调用中原 unsafe 改为 safe，恢复仅重试另一项原有的 safe 调用 |
| [L740](rfcs/0003-tools.md#L740) | 默认值、必填可空值、越界整数和未知字段 | 已验证 | [tools.zig L500](../src/tools.zig#L500) · [wire.zig L80](../src/message/wire.zig#L80) | 同一组类型同时验证必填可空、可省略非空、可省略可空、字段名映射和默认值。两种数字解析模式均拒绝越界、字符串冒充整数和未知字段 |
| [L741](rfcs/0003-tools.md#L741) | Provider 简化了可见 Schema | 已验证 | [kernel.zig L3564](../probes/kernel.zig#L3564) | 测试 Provider 把所有参数声明缩减为 object 后编码 Responses 请求。返回未知字段写入与超出 2000 行的读取，二者都在派发前被拒绝，原始目录不变 |
| [L742](rfcs/0003-tools.md#L742) | 外部声明含组合约束、嵌套本地引用与递归分支 | 已验证 | [code_mode.py L13](../probes/code_mode.py#L13) · [runtime.js L124](../src/codemode/runtime.js#L124) | 嵌套本地引用、路径转义、组合与共享定义按分支渲染。递归、缺失与远程引用仅在所在位置显示 unknown。冻结输入输出声明不变，回环监听端未收到连接 |
| [L743](rfcs/0003-tools.md#L743) | 脚本传入字符串 "42" 和未声明字段，钩子修改其中一项 | 已验证 | [rfc_audit.py L138](../probes/rfc_audit.py#L138) | 钩子只改 extra，派发时 n 仍为字符串 42，字段均保留 |
| [L744](rfcs/0003-tools.md#L744) | 外部工具已成功执行但宿主报告输出不可用 | 已验证 | [hook_recovery.py L384](../probes/hook_recovery.py#L384) | 已完成的外部调用未交付声明的结构化值，记录 completed 与 invalid_output，恢复只交付拒绝 |
| [L745](rfcs/0003-tools.md#L745) | 进度显示过文本，最终 output 为空 | 已验证 | [hook_recovery.py L354](../probes/hook_recovery.py#L354) | 临时进度不写入历史，最终空输出向脚本交付空字符串，模型没有进度文本 |
| [L746](rfcs/0003-tools.md#L746) | 进度中断后恢复已派发的外部调用 | 已验证 | [hook_recovery.py L354](../probes/hook_recovery.py#L354) | 外部工具仅报告进度后丢失，冷启动不重发且交付 interrupted |
| [L747](rfcs/0003-tools.md#L747) | 结果同时携带 Diff 和摘要 | 已验证 | [tool_report.zig L528](../src/host/tool_report.zig#L528) | 同一已提交 edit 同时交给终端和三种协议。终端优先展示结果中的 Diff，模型收到摘要与必要诊断，未收到详情字段 |

## RFC-0004

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L336](rfcs/0004-storage.md#L336) | 成功、失败、取消后分别模拟终态确认丢失 | 已验证 | [rfc_audit.py L17](../probes/rfc_audit.py#L17) | 不同终态均在写入后丢确认，核实后各一条 turn_end，恢复无事件 |
| [L337](rfcs/0004-storage.md#L337) | 仅受理带附件的指导后重启并重投相同 RequestId | 已验证 | [recovery_tests.zig L33](../src/storage/recovery_tests.zig#L33) | 附图指导仅推进版本。重新打开后读取相同图片字节，重投保留输入、轮次 ID 和提交位置 |
| [L338](rfcs/0004-storage.md#L338) | 指导已追加到文件，在 State 替换前后分别中断 | 已验证 | [recovery_tests.zig L33](../src/storage/recovery_tests.zig#L33) | 分别在历史追加后、状态替换后中断。旧状态保留待注入指导，新状态直接复用原文，重试和再次恢复仅见一个原 ID |
| [L339](rfcs/0004-storage.md#L339) | 取消后又完成一轮并压缩 | 已验证 | [recovery_tests.zig L113](../src/storage/recovery_tests.zig#L113) | 取消后完成下一轮并压缩。latestTurn 指向已完成轮次，原未处理指导可按 ID 查询且不进入后续请求 |
| [L340](rfcs/0004-storage.md#L340) | 独立压缩中受理 A、B，摘要发布前后分别崩溃 | 已验证 | [storage/tests.zig L597](../src/storage/tests.zig#L597) | 摘要原子发布两侧均恢复原轮次及指导，不重发摘要 |
| [L341](rfcs/0004-storage.md#L341) | 独立压缩退避时重启两次 | 已验证 | [acceptance.py L590](../probes/acceptance.py#L590) | 独立摘要退避重启两次，无旧计时器、补发受理或额外计费 |
| [L342](rfcs/0004-storage.md#L342) | 空闲时手动压缩失败且有用量 | 已验证 | [acceptance.py L642](../probes/acceptance.py#L642) | 只有 usage，累计 input 123，无 turn_end |
| [L343](rfcs/0004-storage.md#L343) | 摘要含换行、引号和代码片段 | 已验证 | [recovery_tests.zig L170](../src/storage/recovery_tests.zig#L170) | 含引号、换行和代码块的摘要在 JSONL 重新加载后逐字节一致，分叉后仅包装一次 |
| [L344](rfcs/0004-storage.md#L344) | 分块摘要成功后发布确认丢失 | 已验证 | [recovery_tests.zig L375](../src/storage/recovery_tests.zig#L375) | 三块摘要最后一次确认丢失，核实后重复回执无动作。重启逐一核对尝试与用量，分叉统计为空 |
| [L345](rfcs/0004-storage.md#L345) | 同一轮追加指导后工具返回，随后压缩或分叉 | 已验证 | [recovery_tests.zig L324](../src/storage/recovery_tests.zig#L324) | 逐行比较非系统消息的完整编码，保留原 turn、id、timestamp 和工具配对。父端仅用户记录有 RequestId，子端不继承 |
| [L346](rfcs/0004-storage.md#L346) | 长轮次的起始消息已进入摘要，随后恢复并追加指导 | 已验证 | [recovery_tests.zig L436](../src/storage/recovery_tests.zig#L436) | 同一轮完成十次读取，压缩起始任务后恢复仅装载非零偏移开始的后缀。原键按需查询，追加指导后按原轮次完成 |
| [L347](rfcs/0004-storage.md#L347) | 时间戳相同或回拨 | 已验证 | [recovery_tests.zig L324](../src/storage/recovery_tests.zig#L324) | 任务和工具声明同时间戳，指导时间回拨。物理顺序独立于时间和 ID，恢复与分叉逐行核对 |
| [L348](rfcs/0004-storage.md#L348) | 连续两次纯状态提交 | 已验证 | [rfc_audit.py L88](../probes/rfc_audit.py#L88) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 两次配置只推进 revision，核实丢确认并忽略旧确认，历史不变 |
| [L349](rfcs/0004-storage.md#L349) | 两类日志均已追加但 State 未发布 | 已验证 | [recovery_tests.zig L662](../src/storage/recovery_tests.zig#L662) | 确认磁盘两种文件都已追加完整行后中断。只恢复原请求，不重放未发布脚本，重新执行后核对 Store 及历史 |
| [L350](rfcs/0004-storage.md#L350) | Store 未变时连续提交 100 个子调用结果 | 已验证 | [recovery_tests.zig L707](../src/storage/recovery_tests.zig#L707) | 连续 100 次交付沿用同一 Store 引用，核对每次追加偏移、起始记录数和声明及交付数，状态不内联结果 |
| [L351](rfcs/0004-storage.md#L351) | 终态发布前后中断日志清理 | 已验证 | [kernel.zig L3031](../probes/kernel.zig#L3031) | 同一脚本交付后先中断于终态改名前，再在重启后中断于改名后。第一次恢复依靠日志完成脚本，第二次只恢复已发布结果，日志已回收，子调用只派发一次 |
| [L352](rfcs/0004-storage.md#L352) | 空闲、仅执行进度变化、普通两次提交 | 已验证 | [storage/tests.zig L112](../src/storage/tests.zig#L112) · [storage/tests.zig L857](../src/storage/tests.zig#L857) · [kernel.zig L125](../probes/kernel.zig#L125) | 空追加与终态清除均有恢复断言 |
| [L353](rfcs/0004-storage.md#L353) | 追加、同步、改名前后中断或写满 | 已验证 | [faults.zig L68](../src/storage/faults.zig#L68) · [tests.zig L74](../src/storage/tests.zig#L74) | 通过独立 std.Io 在历史与临时状态半写、四次同步和改名处返回 NoSpaceLeft。逐字节比较冷启动快照，核对重试后历史长度与唯一终态 |
| [L354](rfcs/0004-storage.md#L354) | 相同位置、相同长度、不同字节 | 已验证 | [storage/tests.zig L242](../src/storage/tests.zig#L242) · [storage/tests.zig L302](../src/storage/tests.zig#L302) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) | 同长内容替换触发冲突，前段同样核对 |
| [L355](rfcs/0004-storage.md#L355) | 丢失确认、重复确认、旧写者延迟提交 | 已验证 | [tests.zig L48](../src/storage/tests.zig#L48) · [tests.zig L74](../src/storage/tests.zig#L74) · [tests.zig L1608](../src/storage/tests.zig#L1608) · [store.zig L116](../src/native/store.zig#L116) | 新写者在同一 inode 获锁，旧写者在新提交前后均无法发布或核实。确认丢失先核对字节，重复和迟到回执不再派发 |
| [L356](rfcs/0004-storage.md#L356) | 截断 UTF-8、非法完整行、未知版本、越界字段 | 已验证 | [faults.zig L132](../src/storage/faults.zig#L132) · [faults.zig L168](../src/storage/faults.zig#L168) | 逐个测试二至四字节 UTF-8 字符的六个内部切点。已提交区的截短、非法完整行、未知版本和越界 offset 保持原字节并报错，未提交尾部在下次提交时截去 |
| [L357](rfcs/0004-storage.md#L357) | 写入前发现请求在途时重启，与 running 已确认后重启 | 已验证 | [hook_recovery.py L102](../probes/hook_recovery.py#L102) | 写入前的发现阶段恢复后重新检查路径，running 确认后恢复则直接按原 CallId 记录 interrupted |
| [L358](rfcs/0004-storage.md#L358) | 前置钩子改参，running 确认后崩溃 | 已验证 | [hook_recovery.py L102](../probes/hook_recovery.py#L102) | 前置钩子修改 read 和 write 参数，重启时读操作按最终参数重试，写操作中断，均未重复请求钩子 |
| [L359](rfcs/0004-storage.md#L359) | 后置转换前、最终值落盘后分别中断 | 已验证 | [hook_recovery.py L132](../probes/hook_recovery.py#L132) | 转换前重启仅请求原后置钩子，成功或拒绝发布后再次重启均直接复用结果，保留状态和用量 |
| [L360](rfcs/0004-storage.md#L360) | 脚本收到转换值后重启，宿主转换逻辑已变 | 已验证 | [hook_recovery.py L247](../probes/hook_recovery.py#L247) | 第一项的转换已提交时更换进程。重放复用含显式 null 在内的原值，只有第二项接受新转换 |
| [L361](rfcs/0004-storage.md#L361) | 逆序完成的安全读取、已确认写入、脚本交付中断 | 已验证 | [kernel.zig L1329](../probes/kernel.zig#L1329) · [kernel.zig L370](../probes/kernel.zig#L370) · [kernel.zig L840](../probes/kernel.zig#L840) | 已提交的并行结果、写入、脚本交付不再次执行 |
| [L362](rfcs/0004-storage.md#L362) | unsafe 意图确认后分别在派发前、外部生效后中断 | 已验证 | [hook_recovery.py L200](../probes/hook_recovery.py#L200) | 分别在派发前和 stdio MCP 写入计数后丢回执，重启均提示可能已生效，实际副作用次数分别为零和一次 |
| [L363](rfcs/0004-storage.md#L363) | 恢复中任一重放策略为 unsafe、未声明或找不到原工具 | 已验证 | [hook_recovery.py L311](../probes/hook_recovery.py#L311) | unsafe 与 safe 双向变化、当前未声明或移除工具分别比对，未交付时中断，已提交交付时复用结果 |
| [L364](rfcs/0004-storage.md#L364) | 同一 safe 调用在相同进度连续中断五次 | 已验证 | [acceptance.py L441](../probes/acceptance.py#L441) | 前四次按原调用递增，第五次生成 restart_limit |
| [L365](rfcs/0004-storage.md#L365) | 两个容器共享同一 FileSystem.id 和 cwd，恢复时只有另一个容器 | 已验证 | [kernel.zig L2634](../probes/kernel.zig#L2634) | 同一文件系统与 cwd 仅切换 Shell 绑定。待处理钩子报告 BindingMismatch，运行意图按原 ID 中断，不向新目标派发 |
| [L366](rfcs/0004-storage.md#L366) | 空闲时分叉到不同 env | 已验证 | [kernel.zig L3091](../probes/kernel.zig#L3091) | 父子同时发现两个文件系统。子端继承已完成对话，加载自己的指令和只读工具，父端写能力、绑定及项目文件不变 |
| [L367](rfcs/0004-storage.md#L367) | 取消未决 Shell 后重启两次 | 已验证 | [rfc_audit.py L35](../probes/rfc_audit.py#L35) · [kernel.zig L514](../probes/kernel.zig#L514) | 仅一次派发，取消后首次恢复产生一条 interrupted 和一条 cancelled，第二次无重放 |
| [L368](rfcs/0004-storage.md#L368) | 工具成功结果的 Store 确认丢失 | 已验证 | [embed.mjs L200](../probes/embed.mjs#L200) · [kernel.zig L1252](../probes/kernel.zig#L1252) | 工具结果提交后丢确认，核对字节并复用 |
| [L369](rfcs/0004-storage.md#L369) | 物理换段时追加输入、确认丢失 | 已验证 | [recovery_tests.zig L541](../src/storage/recovery_tests.zig#L541) | 指导与结果一起换段，丢确认后核实、重复回执再重启。指导出现一次，旧段摘要值不变 |
| [L370](rfcs/0004-storage.md#L370) | 十万条历史记录位于 from 之前 | 已验证 | [history_window.py L16](../probes/history_window.py#L16) | 十万条合成前缀，记录恢复用量和进程 RSS，移走首段复测 |
| [L371](rfcs/0004-storage.md#L371) | 末段恰好达到 8 MiB，随后仅改配置，再提交两行 | 已验证 | [tests.zig L1480](../src/storage/tests.zig#L1480) | 实盘以完整用户消息填满首段，空历史配置提交未建第二段，回复与轮次终态一起换段，恢复后没有重复基线 |
| [L372](rfcs/0004-storage.md#L372) | 压缩发布未换段，随后普通追加触发换段 | 已验证 | [recovery_tests.zig L541](../src/storage/recovery_tests.zig#L541) | 连续两次压缩留在首段，后续工具结果和指导触发换段，重启后保留跨段配对且只投影最新摘要 |
| [L373](rfcs/0004-storage.md#L373) | from 在旧段末尾，压缩期间又受理新任务 | 已验证 | [recovery_tests.zig L613](../src/storage/recovery_tests.zig#L613) | 压缩期间接受 32 KiB 任务引发换段。恢复从第一段末尾继续到第二段，摘要之前的任务只出现一次 |
| [L374](rfcs/0004-storage.md#L374) | 摘要指针指向其他类型、行中间或未提交区域 | 已验证 | [history_window.py L89](../probes/history_window.py#L89) | 非摘要行、行中、已发布尾后均报 Corrupt，原状态字节不变 |
| [L375](rfcs/0004-storage.md#L375) | 仅更新显式偏好后重启，重复确认同一提交 | 已验证 | [rfc_audit.py L88](../probes/rfc_audit.py#L88) · [storage/tests.zig L1360](../src/storage/tests.zig#L1360) | 只提交偏好，确认丢失后重启恢复原配置，历史偏移不变 |
| [L376](rfcs/0004-storage.md#L376) | 脚本成功后确认丢失，随后压缩、分叉并在子端删键 | 已验证 | [recovery_tests.zig L707](../src/storage/recovery_tests.zig#L707) | 写键成功后丢确认，核实后重开仅见一次写入。压缩后仅凭当前窗口分叉，子端删键不影响父端，双方重开验证 |
| [L377](rfcs/0004-storage.md#L377) | 分叉后删除父 Thread | 已验证 | [cli.py L794](../probes/cli.py#L794) · [storage/tests.zig L1168](../src/storage/tests.zig#L1168) · [storage/tests.zig L510](../src/storage/tests.zig#L510) | 移走父目录后重载，验证副本、模型、Store、回执隔离 |
| [L378](rfcs/0004-storage.md#L378) | 复用大型结果和图片 | 已验证 | [kernel.zig L3151](../probes/kernel.zig#L3151) · [kernel.zig L3219](../probes/kernel.zig#L3219) · [attachments.zig L109](../src/native/attachments.zig#L109) | 两次执行复用同一份 80008 字节全文和同一图片，各目录仅一个文件。缺失或等长替换阻止恢复，原字节复原后恢复配对。另测仅存在于脚本交付日志的图片 |

## RFC-0005

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L227](rfcs/0005-context.md#L227) | W = 200000，默认配置，E 分别为 183616 和 183617 | 已验证 | [context.zig L209](../src/context.zig#L209) · [thread/tests.zig L429](../src/thread/tests.zig#L429) | 精确数值边界及实测基线触发 |
| [L228](rfcs/0005-context.md#L228) | W = 32000，默认配置 | 已验证 | [tests.zig L697](../src/thread/tests.zig#L697) · [context.zig L209](../src/context.zig#L209) | 32000 窗口的默认软边界为 24000。必要输入增至 48000 字节时，保留目标由两个完整步骤缩至一个，输入逐字节保留 |
| [L229](rfcs/0005-context.md#L229) | W = 200000、E = 150000、M = 64000 | 已验证 | [context.zig L209](../src/context.zig#L209) | 49744 和显式 60000 的预算向量 |
| [L230](rfcs/0005-context.md#L230) | 固定开销或必要原文超过 U | 已验证 | [context.zig L209](../src/context.zig#L209) · [thread/tests.zig L445](../src/thread/tests.zig#L445) | 最大整数、硬限制和必要输入失败 |
| [L231](rfcs/0005-context.md#L231) | 最近完整步骤从新到旧分别为 8000、12000、5000 Token，空间充足 | 已验证 | [tests.zig L697](../src/thread/tests.zig#L697) | 逐个核对 5000、12000、8000 Token 的完整步骤。默认 20000 目标仅将最早一步送入摘要，最近两步按序保留 |
| [L232](rfcs/0005-context.md#L232) | 接近触发点或压缩中收到新指导 | 已验证 | [thread/tests.zig L359](../src/thread/tests.zig#L359) · [thread/tests.zig L429](../src/thread/tests.zig#L429) | 不提前启动会话，压缩时接受输入 |
| [L233](rfcs/0005-context.md#L233) | 工具执行中先后收到指导、两次 /compact 和另一条指导 | 已验证 | [recovery_tests.zig L436](../src/storage/recovery_tests.zig#L436) | 第十个读取期间先后接受指导、两次手动压缩和第二条指导。仅配对后启动一次摘要，指导仅依次进入后续请求 |
| [L234](rfcs/0005-context.md#L234) | 独立压缩中启动 Turn，摘要失败或基线失效 | 已验证 | [acceptance.py L543](../probes/acceptance.py#L543) · [thread/tests.zig L359](../src/thread/tests.zig#L359) | 基线失效或未完成摘要都保留原任务与指导，重新选择目标 |
| [L235](rfcs/0005-context.md#L235) | 活跃 Turn 跨多个工具批次，含并行和脚本调用 | 已验证 | [context_window.py L20](../probes/context_window.py#L20) | 两批并行 read 和一个并行调用 read 的脚本均逆序交付。前两批及已消费指导进入摘要，重启后只保留脚本父调用、对应结果和新指导 |
| [L236](rfcs/0005-context.md#L236) | 压缩期间追加两条消息，随后重试请求 | 已验证 | [rfc_audit.py L67](../probes/rfc_audit.py#L67) · [acceptance.py L543](../probes/acceptance.py#L543) | 两条输入按受理顺序进入下一请求，原样重试无重复历史 |
| [L237](rfcs/0005-context.md#L237) | 长轮次中仅保留第 91 至 100 步，恢复或分叉 | 已验证 | [tests.zig L1535](../src/storage/tests.zig#L1535) | 同一轮 99 次 execute 加最终回复。第 1 步任务和第 80 步指导只进入摘要输入，恢复、分叉和重开子端均只见摘要和末十步 |
| [L238](rfcs/0005-context.md#L238) | keepRecentTokens 为 0，最近一次请求因上下文溢出未获回复 | 已验证 | [context_window.py L62](../probes/context_window.py#L62) | 零保留时只压缩已获回复的旧任务。强制摘要和再次请求期间各重启一次，核对 steering、未获回复的输入、注入顺序和历史条数 |
| [L239](rfcs/0005-context.md#L239) | 更换小窗口模型或指定更小的摘要模型 | 已验证 | [rfc_audit.py L342](../probes/rfc_audit.py#L342) · [context_window.py L92](../probes/context_window.py#L92) | 分别切换至 4096 窗口模型、指定 900 窗口摘要模型。后者逐步生成三块，核对每块只携带前一候选和当前步骤，均无来源私有字段 |
| [L240](rfcs/0005-context.md#L240) | 正常返回非空文本，部分或全部标题缺失 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) · [thread/tests.zig L359](../src/thread/tests.zig#L359) | 无标题或标题不完整的结果可发布 |
| [L241](rfcs/0005-context.md#L241) | 空白、仅推理、拒答、工具调用、截断、断流或超限 | 已验证 | [context_window.py L136](../probes/context_window.py#L136) | 已有有效摘要时逐项提交空白、仅推理、拒答、混合工具、截断、文本流中断及超限回复。除用量外无新增记录，指针不变，重启后原窗口可用 |
| [L242](rfcs/0005-context.md#L242) | 分块压缩中途取消或基线失效 | 已验证 | [context_window.py L92](../probes/context_window.py#L92) | 三块摘要的前两块完成后分别按原 ID 取消或更换绑定。迟到回复无效，重启后原三步均在，新候选未发布 |
| [L243](rfcs/0005-context.md#L243) | 连续压缩两次后恢复或分叉 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 连续压缩后只恢复最新摘要 |
| [L244](rfcs/0005-context.md#L244) | 摘要提到已取消的指导或结果未知的操作 | 已验证 | [rfc_audit.py L332](../probes/rfc_audit.py#L332) | 摘要中写入取消任务和未知 Shell 结果，未启动任务，重启仍空闲 |
| [L245](rfcs/0005-context.md#L245) | 摘要记录及指针发布后确认丢失 | 已验证 | [storage/tests.zig L510](../src/storage/tests.zig#L510) | 发布后失确认再核对，仅出现一份摘要 |
| [L246](rfcs/0005-context.md#L246) | 连续低收益、供应商再次溢出 | 已验证 | [tests.zig L744](../src/thread/tests.zig#L744) · [context_window.py L169](../probes/context_window.py#L169) · [context_window.py L62](../probes/context_window.py#L62) · [cli.py L540](../probes/cli.py#L540) | 三次真实低收益后本轮暂停，重启不重放提示，新轮次清零。复验硬预算、二次溢出有界停止和输出截断。CLI 普通模式与 JSON 各提示一次 |
| [L247](rfcs/0005-context.md#L247) | 首次发现、空目录、无 home 或无 ExecutionEnv | 已验证 | [readers.zig L379](../probes/readers.zig#L379) | 空根目录、无 home 时只核对根指令，缺失时正常启动。无执行环境时首次输入直接产生模型请求 |
| [L248](rfcs/0005-context.md#L248) | 指令文件被等长文本替换，技能扫描中途取消 | 已验证 | [readers.zig L405](../probes/readers.zig#L405) · [readers.zig L441](../probes/readers.zig#L441) · [kernel.zig L581](../probes/kernel.zig#L581) | 等长替换改变内容版本。取消第二次技能扫描后，文件和目录 Reader 各关闭一次，下一轮仍使用首次确认的技能索引 |
| [L249](rfcs/0005-context.md#L249) | read 后发现子目录指令，再次读取或压缩后访问 | 已验证 | [kernel.zig L635](../probes/kernel.zig#L635) · [kernel.zig L735](../probes/kernel.zig#L735) | 重新发现已保留文件，未改变来源不重复注入 |
| [L250](rfcs/0005-context.md#L250) | grep、glob 命中大量子目录 | 已验证 | [readers.zig L441](../probes/readers.zig#L441) | grep 和 glob 各命中 96 个带独立指令的目录，均直接继续模型调用。paths 只核对目标祖先，没有打开技能目录 |
| [L251](rfcs/0005-context.md#L251) | 写入检查失败、取消后收到旧回执 | 已验证 | [acceptance.py L351](../probes/acceptance.py#L351) · [kernel.zig L581](../probes/kernel.zig#L581) | 写前发现失败和取消均不写入，过期回执无动作 |
| [L252](rfcs/0005-context.md#L252) | 父子目录指令冲突，脚本首次写入子目录或前置钩子将写入改到该目录 | 已验证 | [kernel.zig L581](../probes/kernel.zig#L581) · [kernel.zig L940](../probes/kernel.zig#L940) | 新路径有未见指令时阻止写入并更新作用域 |
| [L253](rfcs/0005-context.md#L253) | 同名技能及失败的 /reload | 已验证 | [cli.py L574](../probes/cli.py#L574) | 四个来源提供同名技能，两次成功重载均选择项目 .octoii。随后同时更改模型和元数据并使配置失效，原选择仍生效，未读入正文或运行脚本 |
| [L254](rfcs/0005-context.md#L254) | 大型工具结果在请求中被裁剪，随后压缩或分叉时保留该步骤 | 已验证 | [rfc_audit.py L257](../probes/rfc_audit.py#L257) · [schedule.zig L76](../src/thread/schedule.zig#L76) | 小窗口保留配对和首尾，重启及改配置后重试预览一致，压缩旧步骤后切回大窗口恢复 50000 字节原文 |
| [L255](rfcs/0005-context.md#L255) | 多次更新系统声明后压缩或分叉 | 已验证 | [recovery_tests.zig L170](../src/storage/recovery_tests.zig#L170) | 多次更换外部目录后压缩，新声明与首次请求同时发布。分叉后父端差量不进入子端，子端单独建立完整基线 |
| [L256](rfcs/0005-context.md#L256) | 只有物理换段，声明未变化 | 已验证 | [recovery_tests.zig L541](../src/storage/recovery_tests.zig#L541) · [storage/tests.zig L1480](../src/storage/tests.zig#L1480) | 连续压缩未在中间写入系统声明，随后工具结果换段前后仅一条基线，不额外生成摘要 |
| [L257](rfcs/0005-context.md#L257) | 搜索旧段和读取过期输出 | 已验证 | [tests.zig L198](../src/storage/tests.zig#L198) · [tests.zig L1082](../src/storage/tests.zig#L1082) · [fs.zig L13](../src/native/fs.zig#L13) | 内置 grep 查到封存段中的原请求，原生 read 区分已清理的输出、意外删除和普通缺失，核对正文与诊断 |

## RFC-0006

| 原文 | 场景 | 结论 | 证据 | 判定依据或待补条件 |
|---|---|---|---|---|
| [L389](rfcs/0006-host.md#L389) | Native、Embedded、WASM 驱动相同模型事件 | 已验证 | [embed.mjs L650](../probes/embed.mjs#L650) · [browser.html L97](../probes/browser.html#L97) | Zig、C、Node WASI 回放一致，Chrome 核对 C 的原始帧 |
| [L390](rfcs/0006-host.md#L390) | 两个 Thread 共享实现但 cwd 不同，释放其中一个 | 已验证 | [readers.zig L709](../probes/readers.zig#L709) · [readers.zig L134](../probes/readers.zig#L134) | 两个工作目录下同名文件独立。释放一个 Thread 及绑定后，另一方已打开的 Reader、运行中的 Shell 和共享连接上的 RPC 均正确完成 |
| [L391](rfcs/0006-host.md#L391) | 首次发现、活跃 Turn、独立压缩或提交待确认时替换 env | 已验证 | [hook_recovery.py L445](../probes/hook_recovery.py#L445) | 初始发现、模型在途、结束提交待确认和独立压缩期间均拒绝替换，后续发现沿用原绑定 |
| [L392](rfcs/0006-host.md#L392) | 空闲切换，候选发现失败后收到迟到回执 | 已验证 | [kernel.zig L1812](../probes/kernel.zig#L1812) · [embed.mjs L377](../probes/embed.mjs#L377) | 候选撤回和发现失败不更换来源，迟到回执无效，通过后指令和工具整体更新 |
| [L393](rfcs/0006-host.md#L393) | 显式解释器不可用，或远程执行不提供 Shell | 已验证 | [native/shell.zig L355](../src/native/shell.zig#L355) · [kernel.zig L3633](../probes/kernel.zig#L3633) | 显式指定缺失文件或目录均报错。无 Shell 的远端环境隐藏直接入口和脚本目录，强制调用无工具动作 |
| [L394](rfcs/0006-host.md#L394) | 虚拟目录没有进程能力 | 已验证 | [embed.mjs L154](../probes/embed.mjs#L154) · [kernel.zig L201](../probes/kernel.zig#L201) · [kernel.zig L786](../probes/kernel.zig#L786) | 无 Shell 虚拟环境能读写、检索和执行脚本 |
| [L395](rfcs/0006-host.md#L395) | 相同结果分别全量、合并和零进度投递 | 已验证 | [hook_recovery.py L354](../probes/hook_recovery.py#L354) | 全量、合并、无进度三组逐一核对更新，模型输入、交付日志、调用次数、历史和状态一致 |
| [L396](rfcs/0006-host.md#L396) | 普通事件队列已满且提交确认到达 | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [native/driver.zig L579](../src/native/driver.zig#L579) | 队列满载时按实际提交位置核实丢失确认，64 个分片和一条指导无重复 |
| [L397](rfcs/0006-host.md#L397) | 异步操作立即完成，随后销毁并恢复同一 Thread | 已验证 | [kernel.zig L2277](../probes/kernel.zig#L2277) · [browser.html L97](../probes/browser.html#L97) | 原生立即完成后销毁恢复，旧尝试无效。浏览器 12 个同 Ticket 旧回调在宿主层丢弃 |
| [L398](rfcs/0006-host.md#L398) | C 输入在返回后释放，输出需要异步使用 | 已验证 | [embed.c L384](../probes/embed.c#L384) · [embed.c L105](../probes/embed.c#L105) · [embed.mjs L52](../probes/embed.mjs#L52) | C 反复复用输入行并在消费前复制输出缓冲，Wasm 调用后释放输入 |
| [L399](rfcs/0006-host.md#L399) | Wasm 内存增长、越界切片或编码版本不兼容 | 已验证 | [embed.mjs L70](../probes/embed.mjs#L70) · [embed.mjs L503](../probes/embed.mjs#L503) | 强制增长后重取内存视图，越界与版本错误被拒 |
| [L400](rfcs/0006-host.md#L400) | anthropic 仅配置模型、contextWindow 及环境变量中的 API Key | 已验证 | [host/config.zig L437](../src/host/config.zig#L437) · [oauth.py L254](../probes/oauth.py#L254) · [credentials.zig L71](../probes/credentials.zig#L71) | 仅配置模型、contextWindow 与合成 ANTHROPIC_API_KEY，经本地 TLS 代理核对默认 POST https://api.anthropic.com/v1/messages、无重复路径、x-api-key 与 anthropic-version 头及无 Authorization。SSE 正常完成，401 直接认证失败不重试不切协议，合成密钥未进入请求体、事件、诊断或落盘文件 |
| [L401](rfcs/0006-host.md#L401) | 同时配置多个凭据来源 | 已验证 | [host/config.zig L355](../src/host/config.zig#L355) · [host/config.zig L409](../src/host/config.zig#L409) · [oauth.py L239](../probes/oauth.py#L239) · [credentials.zig L63](../probes/credentials.zig#L63) | 来源顺序、错误不回退、匿名、认证失败及合成标记不泄露均有断言 |
| [L402](rfcs/0006-host.md#L402) | 并发刷新和退出 | 已验证 | [oauth.py L141](../probes/oauth.py#L141) · [native/auth.zig L128](../src/native/auth.zig#L128) | 本地 HTTPS 多进程轮换仅一次，退出后不恢复，其他记录不丢失 |
| [L403](rfcs/0006-host.md#L403) | SDK 替换凭据存储 | 已验证 | [credentials.zig L71](../probes/credentials.zig#L71) · [oauth.py L239](../probes/oauth.py#L239) | 自定义存储不依赖默认文件，同名换端点恢复时未发送请求，原目标重试重新解析 |
| [L404](rfcs/0006-host.md#L404) | 表单提交、拒绝、关闭或父调用取消 | 已验证 | [cli.py L1548](../probes/cli.py#L1548) · [host/interaction.zig L136](../src/host/interaction.zig#L136) · [mcp.zig L1601](../src/mcp.zig#L1601) | 提交、拒绝、关闭分别核对响应。父调用取消后丢弃迟到提交。共享非交互连接上两个 Thread 使用相同 Ticket，仅提问方收到 input_required |
| [L405](rfcs/0006-host.md#L405) | URL 模式或非交互请求 | 已验证 | [host/interaction.zig L168](../src/host/interaction.zig#L168) · [cli.py L1548](../probes/cli.py#L1548) · [cli.py L1762](../probes/cli.py#L1762) | 受控打开程序在拒绝和取消时均未运行，同意后仅收到一次完整 URL。服务未完成就断线时报告中断。单次模式的表单和 URL 均不等待输入 |
| [L406](rfcs/0006-host.md#L406) | 单独加载两个 mcp.json，同名服务更换目标 | 已验证 | [mcp.zig L1378](../src/mcp.zig#L1378) · [mcp.zig L1408](../src/mcp.zig#L1408) · [cli.py L1108](../probes/cli.py#L1108) | 服务器整项替换、授权和无连接配置检查 |
| [L407](rfcs/0006-host.md#L407) | 多个服务启动缓慢，首轮只剩 300 ms 宽限期 | 已验证 | [mcp.zig L1660](../src/mcp.zig#L1660) · [mcp.zig L1732](../src/mcp.zig#L1732) · [cli.py L1226](../probes/cli.py#L1226) · [cli.py L1498](../probes/cli.py#L1498) | 三个服务共用 300 ms 预算且后续后台重连不再等待，另验证 250 ms 延迟就绪的服务在 700 ms 绝对截止时间内不会重置同伴宽限期。模型和脚本只看到已就绪目录；重连被阻塞时下一轮仍能完成；启动探测与工具列表阻塞期间停止客户端可在有界时间内完成回收 |
| [L408](rfcs/0006-host.md#L408) | 共享连接断开，多个 Thread 同时需要恢复绑定 | 已验证 | [mcp.zig L1494](../src/mcp.zig#L1494) · [mcp.zig L635](../src/mcp.zig#L635) · [cli.py L449](../probes/cli.py#L449) | 撤销未完成的分页刷新，另注入失效后到达的完整旧目录，两端都不发布。两个 Thread 只重连一次，恢复后不重发未知结果的调用 |
| [L409](rfcs/0006-host.md#L409) | 一个服务失败，另一个通知目录变化 | 已验证 | [cli.py L1201](../probes/cli.py#L1201) · [cli.py L1013](../probes/cli.py#L1013) | 两个服务同时通知，一个在第二页失败，另一个完整替换目录。当前脚本在刷新前后看到同一组名称，第三个服务仍可调用，下一段脚本可调用新工具 |
| [L410](rfcs/0006-host.md#L410) | 项目覆盖已有 Provider 地址或声明 MCP 命令 | 已验证 | [host/config.zig L284](../src/host/config.zig#L284) · [cli.py L1108](../probes/cli.py#L1108) | 项目变更需显式开启，服务端点覆盖被拒 |
| [L411](rfcs/0006-host.md#L411) | 设置 Thread 模型，临时 -m 覆盖后重启，随后清除 Thread 选择 | 已验证 | [cli.py L678](../probes/cli.py#L678) | 选择与清除偏好前后分别逐字节核对历史。跨进程恢复显式选择，清除后再重启并核对新默认模型的实际请求 |
| [L412](rfcs/0006-host.md#L412) | 非法 /reload 与临时 -m 覆盖 | 已验证 | [cli.py L678](../probes/cli.py#L678) | 临时模型遇到非法配置重载后继续成功请求，磁盘偏好和下一次启动均保持原选择 |
| [L413](rfcs/0006-host.md#L413) | 管道、无 TTY、空输入、冲突参数 | 已验证 | [host/cli.zig L263](../src/host/cli.zig#L263) · [cli.py L1672](../probes/cli.py#L1672) | 覆盖空输入、管道、冲突和终端边界 |
| [L414](rfcs/0006-host.md#L414) | 终端和 -p 请求改文件 | 已验证 | [cli.py L721](../probes/cli.py#L721) · [cli.py L759](../probes/cli.py#L759) · [cli.py L1693](../probes/cli.py#L1693) | 终端与单次模式分别从空文件路径创建、覆盖为更短内容，再匹配外部改动后的当前原文，保留无关行 |
| [L415](rfcs/0006-host.md#L415) | -p 恢复已提交意图但无结果的 Shell 或默认 MCP 调用 | 已验证 | [cli.py L1600](../probes/cli.py#L1600) | 真实 -p 进程在 Shell 和 MCP 分别写入计数后被终止。重启原轮次，模型收到中断诊断，计数为一且最终退出成功 |
| [L416](rfcs/0006-host.md#L416) | 流中断、取消、正常完成及 stdout 断开 | 已验证 | [cli.py L513](../probes/cli.py#L513) · [cli.py L739](../probes/cli.py#L739) · [cli.py L1395](../probes/cli.py#L1395) · [cli.py L449](../probes/cli.py#L449) | 正常与断流核对 JSONL 终态，另测取消和等待。已产生副作用后关闭 stdout，进程非零退出且计数仍为一次 |
| [L417](rfcs/0006-host.md#L417) | 窄屏、中文宽字符、长输出与控制字符 | 已验证 | [cli.py L660](../probes/cli.py#L660) · [cli.py L617](../probes/cli.py#L617) | 11 列伪终端显示末四个宽字符并提交全部六个，100 行回复原样保留，Ctrl+O 仅追加详情，清屏序列未透传，退出还原终端属性 |
| [L418](rfcs/0006-host.md#L418) | 跨多个 Step 的嵌入恢复 | 已验证 | [embed.mjs L414](../probes/embed.mjs#L414) | Zig、C、WASI 从摘要指针读取 from，只传连续后缀和 Code Mode 存储。核对 cutoff、指令、工具目录、消息、调用配对和后续脚本取值，逐项比较完整输出 |
| [L419](rfcs/0006-host.md#L419) | 指导受理、重复提交、注入分别发生在三次输出中 | 已验证 | [tool_report.zig L564](../src/host/tool_report.zig#L564) · [tool_report.zig L718](../src/host/tool_report.zig#L718) · [tool_report.zig L846](../src/host/tool_report.zig#L846) · [cli.py L1351](../probes/cli.py#L1351) | 内存与持久化双路径验证同一 RequestId 指导的初次受理、重复提交与后续注入三次输出，并覆盖同轮分批超 128 条、旧轮次与重启后重复回执、非空临时读取提交及真实 PTY 单次受理与同 ID 注入更新 |
| [L420](rfcs/0006-host.md#L420) | 查询原回执失败或输入过大 | 已验证 | [kernel.zig L3315](../probes/kernel.zig#L3315) · [acceptance.py L511](../probes/acceptance.py#L511) · [tests.zig L216](../src/thread/tests.zig#L216) | 恢复原回执时查询失败及编码过大的输入各触发一次 input_rejected。原模型请求继续执行一次，正常结束并写入唯一回复，追加输入没有受理事件 |
| [L421](rfcs/0006-host.md#L421) | 独立压缩期间提交输入，随后按原 CallId 取消压缩 | 已验证 | [thread/tests.zig L359](../src/thread/tests.zig#L359) · [thread/tests.zig L454](../src/thread/tests.zig#L454) | 按首个 ID 取消摘要，继续已受理的请求 |
| [L422](rfcs/0006-host.md#L422) | 首次发现与写入前检查分别在 Native、C 和 Wasm 上完成 | 已验证 | [embed.mjs L170](../probes/embed.mjs#L170) | 三端逐项比较初始和写入前发现 |
| [L423](rfcs/0006-host.md#L423) | 异步宿主分块读取与目录遍历，期间取消一个并行请求 | 已验证 | [readers.zig L134](../probes/readers.zig#L134) · [kernel.zig L3660](../probes/kernel.zig#L3660) | 文件与目录操作分别在读取和 EOF 时取消，独立关闭。每块 1、3、4096 字节时，读取次数变化，结果相同，均派发两个工具、一次后续发现和一次模型请求 |
| [L424](rfcs/0006-host.md#L424) | 开启两个工具钩子，分别驱动直接调用和脚本子调用 | 已验证 | [kernel.zig L1722](../probes/kernel.zig#L1722) · [embed.mjs L249](../probes/embed.mjs#L249) · [rfc_audit.py L138](../probes/rfc_audit.py#L138) | 直接及嵌套钩子的身份、参数和双通道补丁、失败与迟到回执均有断言 |
| [L425](rfcs/0006-host.md#L425) | 同一输入分别使用高级 API 与 step | 已验证 | [kernel.zig L2720](../probes/kernel.zig#L2720) | 同一外部调用经父子前后置钩子。逐一核对事件类型顺序、提交版本、回执、外部调用 Ticket、模型请求字节和执行次数 |
| [L426](rfcs/0006-host.md#L426) | 空数组、仅事件、仅动作或交错的事件与动作 | 已验证 | [kernel.zig L3736](../probes/kernel.zig#L3736) · [embed.c L105](../probes/embed.c#L105) · [embed.mjs L527](../probes/embed.mjs#L527) · [browser.html L97](../probes/browser.html#L97) | SDK（Thread.step 与 NativeDriver）、C ABI（直驱与中继）及 Wasm（Node WASI 与 Chrome）在同一场景下逐项验证空数组、纯事件、纯动作和交错输出消费顺序完全一致，立即结果排队不重入，借用缓冲在后续 step 与线性内存增长前完成复制并保持完整 |
