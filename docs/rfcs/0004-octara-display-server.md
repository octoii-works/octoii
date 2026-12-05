# RFC-0004：Octara Display Server（`octoii ui`）与终端双向联动规格

- **状态**：Proposed（Slice 3 冻结结构化事件形状，Slice 4 接入统一 Block 展示）
- **4A 进展**：`octoii/ui/v1` 使用类型化 Block 请求和 `BlockRef`。Stage 支持右侧、下方和 Peek 放置，原生终端由显式控制权和焦点共同约束输入。Agent Block 支持实时增量及已提交事件去重，File/Diff 评语绑定原始记录。Scene 从已签名的 Session 读取。Browser 已接入宿主批准的静态预览快照，实时导航和 DOM/console 调试待接入。
- **日期**：2026-12-04
- **协议基线**：`octoii/ui/v1`（零历史包袱，全套初始化 `v1` 基线）
- **原生渲染基线**：Octara `0.6.1`。宿主为 SecuritySurface 标记敏感子树，使 `octara.semantic/1` 隐去内容。逐 Block 授权重合成完成后，`PaintedCapture` 只接收已筛选的帧。
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md)

---

## 1. 定位：从「封闭聊天 App」升格为「OS 图形显示服务器」

在 Agent-OS 架构中，不再争论「TUI 还是 GUI 当主界面」——**`ProcKernel` 永远无头常驻，Octara GUI 是这个 OS 的图形显示服务器（Display Server / Window Manager）**：
- **桌面端**（Octara macOS / 外部终端 / CLI）统一连接本机常驻的 **resident `octoii-daemon`**（读侧走只读 `VolumeReader`，写侧走受鉴权 IPC）；
- **iOS 移动端**在应用内嵌 **embedded runtime**，与桌面端共享同一套命令契约、读侧投影与 `OctoiiStore`（`VolumeStore`）。

### 安全读侧前提
- 桌面 GUI / `octoii-client` 仅持有只读 `VolumeReader` 且**仅获签发授权卷（`Catalog` / `Memory` / 获准 `Session`）的读信封**；
- `Secrets` 卷（`VolumePrivacy::Strict`）的密钥与明文消费严格留在宿主进程，UI 仅能读取 `Catalog` 中获准的 Vault 非敏感元数据，高敏录入与生物认证全部封闭在宿主独占的 **`SecuritySurface`** 中。

### 职责互补
- **终端 / CLI**：原生 TUI 使用 `Pty` 驱动与 `octoii proc attach`。结构化 Agent 使用 `octoii proc watch <proc> [--json]`，向标准输出流式写出授权的 Proc 条目，保留终端滚动、文本选区和复制，不切入 alt-screen。JSON 模式输出逐行结构化事件，保留热流和已提交事件的身份。
- **Octara Display Server（macOS 原生 Metal + iOS）**：专攻终端天生吃力的 **6 大高带宽视觉与安全面**：
  1. **Browser**（网页/本地服务实时预览、DOM/console 调试）
  2. **Diff / Changes**（代码改动审阅与行级评论）
  3. **Files**（文件树、大文件与图片/PDF 浏览）
  4. **Artifacts & `ScenePacket`**（长文档共创排版与原生图表）
  5. **真交互 VT 终端窗格**（基于 `octoii-term`，与外部终端共享同一活进程）
  6. **宿主独占 `SecuritySurface`**（Touch ID / Face ID 生物审批与 `Redacted<T>` 凭证录入）

原生 Workbench 与 Stage 使用 Octara 0.6 的系统主题、语义 Token、内置控件及其无障碍和动效设置。`octoii-ui` 组合只读客户端投影与本机显示状态，平台服务和 SecuritySurface 由宿主拥有。

### 执行轴与展示轴

`Workspace → Session → Proc` 管理执行身份、生命周期与权限。`Session → Block` 管理可展示、聚焦和引用的内容。一个 Proc 可关联多个 Block，文件与工件也可以独立存在。Block 持有稳定 `BlockId`，`BlockRef` 组合 `SessionId` 与该 `BlockId`。服务端每次按此引用解析并复核内容权限。Pane 是布局容器，Stage 与 Peek 是呈现位置。

| `BlockKind` | 内容引用与通道 |
| --- | --- |
| `Terminal(proc_id)` | 交互 VT，经 `octoii-term` 快照、实时字节流及 scrollback 分页 |
| `Agent(proc_id)` | 结构化 Agent，经 `EntryDelta` 热流与 Session 中按 Proc 分流的冷事件 |
| `Diff(ref)` | 经授权的工作区发行代与版本范围，支持精确文件差异 |
| `File(ref)` | 经授权的文件路径和版本范围 |
| `Artifact(id)` | 持久工件正文与附件 |
| `Scene(id)` | 声明式 `ScenePacket` |
| `Browser(tab_id)` | 宿主管理的受控预览页 |

Slice 4 以 `BlockKind` 与 `BlockRef` 收口 `ViewKind`、`PaneContent` 和展示侧目标标识。各 Block 保留原生读取通道。宿主独占的 `SecuritySurface` 不属于 Block，无法通过 Block 注册、扩展、聚焦或截屏。

`BlockRef::agent(session_id, proc_id)` 使用 `octoii/v1/block/agent` 派生稳定标识。一个 Proc 在不同视图和实例代次中使用同一个 Agent Block 标识。

### 结构化 Proc 条目

Slice 3 在 Direct（Codex / Claude）、Acp（优先 v2、兼容 v1）与 Builtin 的驱动边界归一化统一的 `ProcEntry`，其 `body` 为下列七种 `EntryBody`。驱动可补充可选结构字段，渲染只匹配语义类型。

| 类型 | 内容与原生呈现 |
| --- | --- |
| `Message` | 流式 Markdown 正文 |
| `Reasoning` | 默认折叠为一行实时摘要，按需展开 |
| `Action(ProcAction)` | `Read/Search` 探索项按相邻活动自动合批；同时支持 `Command`、`FileEdit`、`ToolCall`。FileEdit 可携带精确 Diff，关联对应的 Diff Block 与草稿锚点 |
| `Plan` | 步骤清单与进度 |
| `Interaction(InteractionPrompt)` | 审批、提问、密钥请求的安全摘要，汇入 `Blocked` / Action Dock。敏感答案只在宿主 `SecuritySurface` 消费 |
| `Artifact(ArtifactLink)` | 文档、图表、`ScenePacket` 或截图的紧凑引用卡 |
| `Status(StatusEntry)` | `SubProc` 活卡片支持进入 Peek；`Notice` 呈现 `NeedsHandoff`、配额、`Unknown` 等状态边界 |

每项按 `(proc_id, instance_gen, run_id, entry_id)` 寻址，执行关联通过可选 `dispatch_id` 表达。驱动为同一项复用稳定 ID，热流 `EntryDelta` 只修改临时投影，提交后的完整冷事件替换同一项。已提交项以首次出现的冷日志位置（`source_seq` 与同事件内顺序）排序，内容以最高已提交 revision 为准。晚到的热流不改动已提交项，重复回放不新增条目。热流的文本追加带字节偏移，遇缺口等待完整项或重同步。桌面和 iOS 使用 Octara 0.6 原生组件呈现以上语义，终端 watch 使用同一归约规则。

---

## 2. 桌面双运行形态：Full Workbench 与 Stage 视觉伴随模式

两种形态共享同一套 `Workspace → Session (Tab) → Split Pane Tree` 模型，可随时一键切换（`stage.toggle`）：

| 形态 | 适用场景 | 窗口排布 |
| --- | --- | --- |
| **Full Workbench（完整工作台）** | 单屏一体化使用、多任务全局审阅、桌面端主导操作 | 左侧栏（顶部动态 **`Blocked`** 分组、Pinned、Workspace 分组；单进程 `Session` 隐式折叠为单行，多进程平铺列出，由 `depth = 0` 派生的 `depth = 1` 进程带轻角标 `← p1`，无多层嵌套树；`Kill` `depth = 0` 进程时默认勾选 `--cascade` 连带停止其派生活跃 `Agent`）+ 任意平等分屏树（可自由混排 `Acp`/`Direct`/`Builtin` 结构化流、`octoii-term` 真终端、`Changes`、`Files`、`Artifact`、`Browser`） |
| **Stage 视觉伴随模式（Slice 1 优先落地，落实 `D-6`）** | 习惯主力停留在 Ghostty / Neovim / tmux，需要纯净视觉面辅助审阅 | **隐藏侧栏与对话流，专供 `Diff / File / Artifact / Browser / Scene` Block**；Follow 按活跃 `Session` / `Worktree` 切换 Block，已在编写中的 `AnchoredDraft` 保持原锚点 |

---

## 3. 受控 Display Server 命令面（`octoii ui`，协议 `octoii/ui/v1`）

命令通过受鉴权的本地 UDS（`0600` + 能力校验）路由至当前运行的 Octara 宿主实例（绝不重复拉起新进程），并统一经过 `Syscall` + `Gate` 校验 `ProcToken` 与权限边界。

### 3.1 命令契约表

| 命令 | 参数与行为 | 授权与安全要求 |
| --- | --- | --- |
| `octoii ui ls` | 返回授权窗口、`Session` 与分屏树，Pane 节点携带 `pane_id`、`block_ref`、`block_kind` 和 `focused` | `view:read`，只返回授权 Block 元数据 |
| `octoii ui status` | 返回窗口模式（`full \| stage`）、`follow` 状态、焦点 `BlockRef` 与扩展状态 | `view:read` |
| `octoii ui open <kind>` | `<kind>` 取 `terminal \| agent \| diff \| file \| artifact \| browser \| scene`；解析或创建获准 Block 并返回 `BlockRef`<br>选项：`--session <id>`、`--target <ref>`、`--place right \| down \| replace \| peek`、`--focus true \| false` | `view:write`；**Agent 调用默认强制 `focus = false`**（落实 `D-5`） |
| `octoii ui focus <block-id>` | 按 `BlockRef` 解析当前承载该内容的 Pane 并聚焦 | 仅人类 CLI 或用户显式指令触发 |
| `octoii ui do <action> [json]` | 受控窗口/布局命令：`pane.split`、`pane.swap`、`pane.zoom`、`pane.close`、`pane.balance`、`stage.toggle`、`stage.follow` | `view:write`；Agent 调用默认 `focus = false` |
| `octoii ui shot [path]` | 将冻结帧中的图层按 `BlockRef` 逐层授权并重合成 PNG；可指定单一 Block 或在 Slice 4 导出获权混合视图 | 见 3.2 节逐层权限交集规则；指定导出路径时另验输出路径写权限 |

Browser 的静态预览由宿主在 `<profile>/proc.v1/previews/` 注册。目录权限为 `0700`。记录为权限 `0600` 的 JSON 文件，文件名取该文件原始字节的 BLAKE3 十六进制摘要并加 `.json`。记录字段为 `session`、`proc`、`instance_gen`、`title`、`socket`、`content_blake3` 和可选的 `allow_capture`。前两个字段使用 Session 和 Proc 的完整十六进制 ID。宿主批准的同目录 Unix socket 在连接后发送一个大端 `u32` 长度及对应的 UTF-8 文档，最多 32 KiB。CLI 使用 `octoii ui open browser --session <id> --target <manifest-digest>`。打开时校验文档摘要和 `preview:read`，截屏还需记录允许与主体具备 `preview:capture`。移除记录即拒绝后续打开与截屏。

### 3.2 五条安全与体验硬约束

1. **焦点礼仪（绝不抢键盘）**：Agent 通过 `Syscall` 调 `octoii ui open / do` 默认强制 `focus = false`；人类在终端主动敲 CLI 默认 `focus = true`。
2. **冻结帧已授权图层重合成 `ui shot`**：
   - 截屏**绝不是直接抓取屏幕像素后再事后打码**，而是由宿主从**同一冻结帧**的渲染场景图中**仅提取已授权图层重新合成**：
     - **Slice 1 最小安全面**：仅允许导出宿主生成的指定受控 Artifact Pane（需对应 `Session` 的 `view:read`）；
     - **Slice 4 混合窗口逐 Block 核验**：`Artifact`/`Diff`/`File`/`Scene`/`Agent` 需对应 `Session` 的 `view:read`；`Browser` 单独要求 `preview:capture` 且仅限受控 preview tab；**Terminal 默认排除**。调用方通过 `ui shot --include-terminal` 请求纳入终端，并独立通过 `terminal:capture` 校验（终端一旦将未入库凭据绘制进纹理，图层筛选无法再分离像素）；
     - **默认排除（Fail-Closed）**：任何未知图层、未授权的其他 `Session` Pane、普通用户浏览器窗口、覆盖层、**已采样敏感背景的缓存/模糊纹理**、`SecuritySurface` 与 `Redacted<T>` 区域均不进入合成图（以中性占位掩码替代）；
     - 写入目标路径前校验输出路径写权限，写入失败时清理临时文件绝不遗留半截截图。
3. **无未授权弹窗阻塞**：Agent 调用 `ui` 命令若缺参或权限不足，直接返回结构化错误 JSON 并退出非零，绝不弹交互框卡住后台任务。
4. **`octoii-script` 与 `init.ts` 主体权限隔离**：
   - 全 OS 仅保留 **`octoii-script`（QuickJS-NG v0.18.0，擦除式 TS/JS + 自动生成 `octoii.d.ts`）** 一套脚本引擎，不引入 Lua 或无沙盒 JS Mods；
   - **防止配置持久化提权**：严禁让“Agent 修改 `~/.config/octoii/init.ts` 注册快捷键 → 人类日后按键触发”变成持久化高权通道。每次脚本运行必须绑定明确的 **`principal`**、允许访问的模块目录、方法白名单、资源预算与持久化范围；每次 host call 重新过 `Gate`；
   - `init.ts` 的安装、变更与重载必须经**宿主显式授权**；UI 按键/输入事件仅是触发源，**绝不可充当生物审批或隐式高权许可**；
   - macOS 宿主通过 **Shortcuts → Review init.ts…** 预览并安装本窗口的快捷键。配置导出 `{ shortcuts: [{ chord: "mod+alt+w", action: "show_workbench" }] }`。配置 VM 不暴露宿主方法、模块或持久状态。当前动作仅限 `show_workbench` 和 `close_peek`，每次新开窗口须重新授权；
   - Agent 与社区扩展的自定义视觉面板统一走声明式 **`ScenePacket`（`octara.scene/1`）**，严禁扩展覆盖 `SecuritySurface`。Daemon 发布和宿主渲染使用同一 Octara 0.6 解析与视图构建校验，`role` 字段使用 `SemanticRole` 的值。
5. **高敏输入源头隔离**：密码提示、密钥收集与 `SecuritySurface` 录入内容从源头禁止进入 `AnchoredDraft`、冷日志与本地全文索引。

---

## 4. 终端 ↔ Display Server 双向联动与 `AnchoredDraft`

### 4.1 终端 → Display Server（正向推视觉）
- 原生 TUI 走 `proc attach`，结构化输出走流式 `proc watch`。用户可调用 `octoii ui open` 将获权目标解析成 Block，展示于 Pane 或 Peek。
- **智能链接识别**：终端文本中出现 `src/foo.rs:42`、`octoii-artifact://<id>`、`http://localhost:<port>` 或 `<host>/<proc_ref>` 时，解析获权 `BlockRef` 后跳转。
- **Follow 自动跟随**：活跃 `Session` / `Worktree` 更新当前展示 `BlockRef`，不会改写已建立的草稿锚点。

### 4.2 Display Server → 终端 / Proc（`AnchoredDraft` 反向回流）

所有反向回流草稿统一为 **`AnchoredDraft`**，创建时静态绑定 **`(source_block_ref, proc_id, instance_gen, source_cursor, range)`**。Follow 切换或目标 Proc 退出时，草稿保留原锚点，由用户显式确认或改派。

| GUI 动作 | `AnchoredDraft` 载体 | 静态锚点与投递行为 |
| --- | --- | --- |
| **Diff 行级评论** | `ReviewFeedback { path, lines, comment }` | 创建时锚定 Diff Block 与目标 Proc；写入该目标的 `AnchoredDraft` 或一键 `Send N comments` 发往原锚定 Proc |
| **Artifact / Files 划词 `Cite`** | `QuotePart { source, range, excerpt }` | 通过 Liquid Glass `[ Cite  Copy ]` 条锚定原 `Session`/`Proc` 与版本游标写入草稿，终端/TUI 可补充说明后发送 |
| **Browser 调试抓图/报错** | `ArtifactId`（受控截图）+ console/DOM 摘要 | 静态锚定原 `Session`/`Proc`，经 `StagedBlob` → `BlobRef` 持久化后附入草稿 |
| **Touch ID / Keychain 安全确认** | `SignedApproval` / 一次性 `SecretRef` | 唤起宿主独占 `SecuritySurface`：在线持租宿主重新复核请求仍待决、摘要一致且未过期后原子写入 `approvals/dec/<id>`；离线端仅将签名意图写入 `Inbox`；新增 Secret 在 `Secrets` 卷提交使 `SecretRef` 可消费后才向请求方回报成功 |

---

## 5. Slice 4：Octara 内置真交互 VT 终端窗格（基于 `octoii-term`）

在原生 Workbench 中加入可交互的终端窗格：

1. **共享同一套受鉴权 `octoii-term` 底座**：GUI 终端窗格作为 `octoii-term` 的普通受控 `Viewer`，与外部 Ghostty 的 `octoii proc attach` 共享同一个 `octoii-term-holder` 进程，遵循完整的 `Observer`/`Controller` 与 `(attachment_gen, owner_epoch)` 写入校验。
2. **零拷贝 GPU 渲染**：消费 `octoii-term` 的 Rex 三层接入（首屏快照 + 经 OSC 52 过滤的实时字节流 + 后台 scrollback 分页），经 Octara `ExternalTextSource` / `ExternalExtentSource` 零拷贝送入 Metal 渲染，各窗格独立保有滚动位置与文本选区。
3. **Peek 浮层与无损脱离**：
   - 点击侧栏中后台子 `Proc` 先在轻量 **Peek 浮层**中即时打开查看/交互，按一键晋升为正式 Split Pane；
   - 关闭 Pane 或切换 Tab 仅触发 `octoii-term::detach(viewer_id, attachment_gen)`（绝不杀进程），结束进程永远是显式的 `Kill`。

---

## 6. iOS 移动控制塔协同

采用两级原生导航，通过只读客户端适配 `Workspace → Session → Proc` 与 `Inbox` 离线协议：
- **根目录**：顶部动态 **`Blocked`** 分组（审批、提问、OSC 7501 `blocked`、配额触顶/预算到达），下方为按 Workspace 分组的 `Session` 卡片（单进程隐式折叠，多进程显示活跃角标）+ 底部快捷派活条（展示非热路径 `QuotaTracker` 观测状态，不依赖跨设备配额强一致）。
- **详情页**：底部单手拇指栏在当前 `Session` 的各 `Proc`（`Acp`/`Direct`/`Builtin` 结构化流、`Pty` 停稳快照/在线实时终端）与 `Diff` / `Artifact` / `Files` 间切换。
- **诚实的离线投影与签批边界**：
  - 读侧通过 `ReadView::read_inbox_pending` + detached 通知零写锁合并权威主流与待处理 `Inbox` 分支；
  - 将 `Acked` / `Expired` / `Rejected` / `Executed` 分开投影：尚未经主控 `AckInboxHead` 收敛的离线签批或指令始终标注为**「待主控处理（Pending host）」**，**仅在收到权威执行回执后才显示为已执行**；
  - 状态折叠严格按 `(proc_id, instance_gen, source_seq)` 排序，防止晚到的远端 `Blocked` 覆盖已提交的 `Exited`；
  - 离线 Face ID 仅签发待审意图写入 `Inbox`，**绝不延长已过期的执行许可**；跨设备 Secret 收集在 `Secrets` 卷提交使 `SecretRef` 可消费后，才向请求方回报成功。

---

## 7. 分阶段验收门禁

### Slice 1 退出门禁（Stage 单受控 Artifact 闭环）
1. **焦点礼仪**：验证 Agent 调 `octoii ui open / do` 默认不抢占前台焦点。
2. **Stage 单受控 Artifact 与 `AnchoredDraft` 防漂移**：Ghostty 跑 `octoii` 启动 `Session` → Stage 伴随窗打开 1 个宿主生成的受控 Artifact → 划词 `Cite` 生成 `AnchoredDraft` 后，Follow 切换到另一个 `Session` 再点击发送，验证仍准确发往原锚定 `Session` / `Proc`（绝不误发）；关闭 GUI 仅 `detach`、进程零中断。
3. **受控 Artifact `ui shot`**：验证仅能导出已获 `view:read` 授权的受控 Artifact Pane，跨 `Session` 或未授权路径被拒且写入失败时无临时文件残留。

### Slice 3 结构化驱动门禁

验证 Direct、Acp v2/v1 与 Builtin 输出同一 `ProcEntry` 语义。重放重复、乱序与断线缺块，验证按项归约、冷热收敛与敏感输入隔离。

### Slice 4 退出门禁（统一 Block、内置真 VT、全混合图层与四步故障投影）
1. **参考硬件渲染基准（区分默认参数与实测承诺）**：复用 M4B `FrameTelemetry`，在参考 Apple Silicon 桌面设备上验证 Stage 视图切换与 Follow 跟随 p95 < 20 ms，以及内置 VT 终端在高速刷屏基准（如 `cargo test` / spinner）下的流畅帧率与零 UI 阻塞。
   - Apple Silicon 投影基线可用 `cargo test -p octoii-desktop --lib stage_frame_telemetry_under_terminal_output -- --ignored --nocapture` 复测。该测试测量无窗口 Stage、Follow 和 VT 到 UI 投影，记录 Octara 投影耗时。原生窗口呈现、显示器帧率和真实 PTY 持续负载仍需按本门禁单独验收。
   - 原生基线在 M4 MacBook Air 的 60 Hz 窗口会话上使用 `f480325`、Metal 4 和每组 40 次操作。桌面收到命令到实际 scanout 的 p95 为 Stage 空闲 70.48 ms、高刷 146.32 ms，Follow 空闲 134.82 ms、高刷 116.91 ms。显示回调到 scanout 的 p95 为 49.86–49.94 ms。并行编译造成了主机压力。稳定刷屏阶段的呈现速率为 38.05 FPS，随后 20 次重入中有 3 次等待首个实时 VT 超时。此基线未达到本门禁，终端切换优化需按同一口径复测。
   - Metal 3 对照试验的显示回调到 scanout 的 p95 为 49.83–49.92 ms。两种提交方式的显示目标时间均约领先回调 49.8 ms，实际呈现时间吻合该显示目标。高刷 Follow 样本有超时，短试验不用于比较两种后端的吞吐。
   - 画面合批和同步输出边界接入补齐后，120 Hz 名义刷屏短测的 9 次 feed open 均成功，p95 为 786 ms。每组 6 次操作的桌面命令到 scanout p95 为 Stage 69.98 ms、Follow 93.01 ms。显示回调到 scanout 仍约 50 ms。
   - 发布前的软件 A/B 使用 crates.io 的 `octoii-term 0.0.1`，在同一台 60 Hz M4 MacBook Air 锁屏时顺序运行。120 Hz 名义刷屏下每组记录 36 次 feed open、24 次 Follow，均无超时。daemon 直接校验终端 Pane 的 Proc 实例，定期检查点在状态锁外写入，Follow 复用当前显示连接已确认的启用状态。

     | 软件路径 p95 | 优化前 | 优化后 |
     | --- | ---: | ---: |
     | Feed open | 43.65 ms | 1.00 ms |
     | Follow 的 CLI 启动到桌面收到命令 | 63.66 ms | 28.01 ms |
     | Follow 的桌面收到命令到首个实时 VT 提交 | 50.86 ms | 10.93 ms |

     本轮终点为软件提交。物理 scanout 沿用前述原生测量，20 ms 呈现门禁仍未通过。
2. **混合窗口 `ui shot` 与 `init.ts` 权限隔离验收**：
   - 构造同时包含受控 `Browser`、未授 `terminal:capture` 的普通终端、另一 `Session` Pane、正在展示的 `SecuritySurface` 与 `Redacted<T>` 哨兵的混合窗口，明确断言每个获权 Pane 可出现的像素范围，验证未授权终端、未知图层与采样敏感背景的缓存纹理全部被排除；
   - 验证未经宿主授权的 `init.ts` 配置重载被拒绝，且脚本注册快捷键无法绕过 `Gate` 触发高权动作或替代生物审批。
3. **四步黄金故障 UI 投影**：在「手机离线签批 → 主控失租 → Hub GC → 反向重连」全过程中，验证手机与桌面 UI 始终将未确认意图标为「待主控处理」，过期条目记为 `Expired` 且不误显为已执行。
4. **Block 联动**：桌面与 iOS 渲染同一七类 Proc 条目；验证探索活动合批、FileEdit 打开精确 Diff Block 并静态锚定草稿、SubProc 点入 Peek 及 Pane 重排后 BlockRef 保持稳定。`proc watch --json` 输出同形事件，默认模式保留终端滚动和选区。
