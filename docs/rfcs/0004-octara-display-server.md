# RFC-0004：Octara Display Server（`octoii ui`）与终端双向联动规格

- **状态**：Proposed（面向 Slice 1 / Slice 4 实施基线；不改动当前 v4 代码）
- **日期**：2026-12-04
- **协议基线**：`octoii/ui/v1`（零历史包袱，全套初始化 `v1` 基线）
- **关联文档**：[UI_DESIGN.md](../UI_DESIGN.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md)

---

## 1. 定位：从「封闭聊天 App」升格为「OS 图形显示服务器」

在 Agent-OS 架构中，不再争论「TUI 还是 GUI 当主界面」——**`ProcKernel` 永远无头常驻，Octara GUI 是这个 OS 的图形显示服务器（Display Server / Window Manager）**：
- **桌面端**（Octara macOS / 外部终端 / CLI / 伴侣 TUI）统一连接本机常驻的 **resident `octoii-daemon`**（读侧走只读 `VolumeReader`，写侧走受鉴权 IPC）；
- **iOS 移动端**在应用内嵌 **embedded runtime**，与桌面端共享同一套命令契约、读侧投影与 `OctoiiStore`（`VolumeStore`）。

### 安全读侧前提
- 桌面 GUI / `octoii-client` 仅持有只读 `VolumeReader` 且**仅获签发授权卷（`Catalog` / `Memory` / 获准 `Session`）的读信封**；
- `Secrets` 卷（`VolumePrivacy::Strict`）的密钥与明文消费严格留在宿主进程，UI 仅能读取 `Catalog` 中获准的 Vault 非敏感元数据，高敏录入与生物认证全部封闭在宿主独占的 **`SecuritySurface`** 中。

### 职责互补
- **终端 / CLI / 伴侣 TUI**：承接高频键盘流、shell 管道组合、SSH 远端操作与秒级进程调度。
- **Octara Display Server（macOS 原生 Metal + iOS）**：专攻终端天生吃力的 **6 大高带宽视觉与安全面**：
  1. **Browser**（网页/本地服务实时预览、DOM/console 调试）
  2. **Diff / Changes**（代码改动审阅与行级评论）
  3. **Files**（文件树、大文件与图片/PDF 浏览）
  4. **Artifacts & `ScenePacket`**（长文档共创排版与原生图表）
  5. **真交互 VT 终端窗格**（基于 `octoii-term`，与外部终端共享同一活进程）
  6. **宿主独占 `SecuritySurface`**（Touch ID / Face ID 生物审批与 `Redacted<T>` 凭证录入）

视觉美学、零分割线 Glass 层次、四条对齐轴与渲染预算严格沿用 [UI_DESIGN.md](../UI_DESIGN.md)。

---

## 2. 桌面双运行形态：Full Workbench 与 Stage 视觉伴随模式

两种形态共享同一套 `Workspace → Session (Tab) → Split Pane Tree` 模型，可随时一键切换（`stage.toggle`）：

| 形态 | 适用场景 | 窗口排布 |
| --- | --- | --- |
| **Full Workbench（完整工作台）** | 单屏一体化使用、多任务全局审阅、桌面端主导操作 | 左侧栏（顶部动态 **`Blocked`** 分组、Pinned、Workspace 分组；单进程 `Session` 隐式折叠为单行，多进程平铺列出，由 `depth = 0` 派生的 `depth = 1` 进程带轻角标 `← p1`，无多层嵌套树；`Kill` `depth = 0` 进程时默认勾选 `--cascade` 连带停止其派生活跃 `Agent`）+ 任意平等分屏树（可自由混排 `Acp`/`Direct`/`Builtin` 结构化流、`octoii-term` 真终端、`Changes`、`Files`、`Artifact`、`Browser`） |
| **Stage 视觉伴随模式（Slice 1 优先落地，落实 `D-6`）** | 习惯主力停留在 Ghostty / Neovim / tmux / 伴侣 TUI，需要纯净视觉面辅助审阅 | **隐藏侧栏与对话流，100% 面积专供 `Diff / Files / Artifact / Browser / ScenePacket`**；支持 **Follow 模式**（自动跟随终端中当前活跃的 `Session` / `Worktree` 切换视觉展示；已在编写中的 `AnchoredDraft` 保持原目标锚定不漂移） |

---

## 3. 受控 Display Server 命令面（`octoii ui`，协议 `octoii/ui/v1`）

命令通过受鉴权的本地 UDS（`0600` + 能力校验）路由至当前运行的 Octara 宿主实例（绝不重复拉起新进程），并统一经过 `Syscall` + `Gate` 校验 `ProcToken` 与权限边界。

### 3.1 命令契约表

| 命令 | 参数与行为 | 授权与安全要求 |
| --- | --- | --- |
| `octoii ui ls` | 返回调用方获权可见的窗口 → `Session` → `Split Pane` 树结构（含 `pane_id`、`view_kind`、`session_id`、`proc_id`、`focused`） | `view:read`（仅返回授权范围，跨 `Session` 未授权 Pane 不泄露标题/URL） |
| `octoii ui status` | 返回窗口模式（`full \| stage`）、`follow` 状态、当前焦点 Pane 摘要与扩展状态 | `view:read` |
| `octoii ui open <kind>` | `<kind>`: `diff \| files \| artifact \| browser \| scene \| html \| proc`<br>选项：`--session <id>`、`--target <ref>`、`--place right \| down \| replace \| peek`、`--focus true \| false` | `view:write`；**Agent 调用默认强制 `focus = false`**（落实 `D-5`） |
| `octoii ui focus <id>` | 聚焦指定 `pane_id`、`session_id` 或 `proc_id` | 仅人类 CLI 或用户显式指令触发 |
| `octoii ui do <action> [json]` | 受控窗口/布局命令：`pane.split`、`pane.swap`、`pane.zoom`、`pane.close`、`pane.balance`、`stage.toggle`、`stage.follow` | `view:write`；Agent 调用默认 `focus = false` |
| `octoii ui shot [path]` | 导出**已授权图层重合成 PNG** 并返回绝对路径与尺寸（**Slice 1 仅开放宿主生成的指定受控 Artifact Pane**；整窗混合截图与终端 Pane 导出待 Slice 4 开放） | 见 3.2 节逐层权限交集规则；指定导出路径时另验输出路径写权限 |

### 3.2 五条安全与体验硬约束

1. **焦点礼仪（绝不抢键盘）**：Agent 通过 `Syscall` 调 `octoii ui open / do` 默认强制 `focus = false`；人类在终端主动敲 CLI 默认 `focus = true`。
2. **冻结帧已授权图层重合成 `ui shot`**：
   - 截屏**绝不是直接抓取屏幕像素后再事后打码**，而是由宿主从**同一冻结帧**的渲染场景图中**仅提取已授权图层重新合成**：
     - **Slice 1 最小安全面**：仅允许导出宿主生成的指定受控 Artifact Pane（需对应 `Session` 的 `view:read`）；
     - **Slice 4 混合窗口逐 Pane 核验**：`Artifact`/`Diff`/`Files`/`ScenePacket` 需对应 `Session` 的 `view:read`；`Browser` 单独要求 `preview:capture` 且仅限受控 preview tab；**终端 Pane 默认排除，后续单列独立的 `terminal:capture` 权限**（因终端一旦将未入库凭据绘制进纹理，图层筛选无法再分离像素）；
     - **默认排除（Fail-Closed）**：任何未知图层、未授权的其他 `Session` Pane、普通用户浏览器窗口、覆盖层、**已采样敏感背景的缓存/模糊纹理**、`SecuritySurface` 与 `Redacted<T>` 区域均不进入合成图（以中性占位掩码替代）；
     - 写入目标路径前校验输出路径写权限，写入失败时清理临时文件绝不遗留半截截图。
3. **无未授权弹窗阻塞**：Agent 调用 `ui` 命令若缺参或权限不足，直接返回结构化错误 JSON 并退出非零，绝不弹交互框卡住后台任务。
4. **`octoii-script` 与 `init.ts` 主体权限隔离**：
   - 全 OS 仅保留 **`octoii-script`（QuickJS-NG v0.18.0，擦除式 TS/JS + 自动生成 `octoii.d.ts`）** 一套脚本引擎，不引入 Lua 或无沙盒 JS Mods；
   - **防止配置持久化提权**：严禁让“Agent 修改 `~/.config/octoii/init.ts` 注册快捷键 → 人类日后按键触发”变成持久化高权通道。每次脚本运行必须绑定明确的 **`principal`**、允许访问的模块目录、方法白名单、资源预算与持久化范围；每次 host call 重新过 `Gate`；
   - `init.ts` 的安装、变更与重载必须经**宿主显式授权**；UI 按键/输入事件仅是触发源，**绝不可充当生物审批或隐式高权许可**；
   - Agent 与社区扩展的自定义视觉面板统一走声明式 **`ScenePacket`（`octara.scene/1`）**，严禁扩展覆盖 `SecuritySurface`。
5. **高敏输入源头隔离**：密码提示、密钥收集与 `SecuritySurface` 录入内容从源头禁止进入 `AnchoredDraft`、冷日志与本地全文索引。

---

## 4. 终端 ↔ Display Server 双向联动与 `AnchoredDraft`

### 4.1 终端 / 伴侣 TUI → Display Server（正向推视觉）
- **单键直推**：在伴侣 TUI 或 `octoii` 终端会话中按单键（`d` Diff / `f` Files / `a` Artifact / `b` Browser / `p` Peek），向当前 `Session` 触发 `octoii ui open`。
- **智能链接识别**：终端文本中出现 `src/foo.rs:42`、`octoii-artifact://<id>`、`http://localhost:<port>` 或 `<host>/<proc_ref>` 时，支持快捷跳转或 Cmd+点击拉起对应视觉 Pane / Peek。
- **Follow 自动跟随**：Stage 模式开启 Follow 后，终端切换 `Session` / `Worktree` 时，Stage 窗口即时切到对应工作现场的 `Changes / Files / Artifact`。

### 4.2 Display Server → 终端 / Proc（`AnchoredDraft` 反向回流）

为彻底杜绝「在 A 的 Diff 里写评语，点击发送前 Follow 切到了 B 导致发错人」，所有反向回流草稿统一为 **`AnchoredDraft`**——**在创建瞬间静态绑定 `(session_id, proc_id, instance_gen, source_cursor, range)`**，绝不绑定“发送时的当前活跃 Proc”；若目标变化（Follow 切换或目标进程已退出），原草稿保持静态锚定并安全保留，由用户显式确认或改派：

| GUI 动作 | `AnchoredDraft` 载体 | 静态锚点与投递行为 |
| --- | --- | --- |
| **Changes 行级评论** | `ReviewFeedback { path, lines, comment }` | 创建时锚定 `(session_id, proc_id, instance_gen, source_cursor)`；写入该目标的 `AnchoredDraft` 或一键 `Send N comments` 发往原锚定 `Proc` |
| **Artifact / Files 划词 `Cite`** | `QuotePart { source, range, excerpt }` | 通过 Liquid Glass `[ Cite  Copy ]` 条锚定原 `Session`/`Proc` 与版本游标写入草稿，终端/TUI 可补充说明后发送 |
| **Browser 调试抓图/报错** | `ArtifactId`（受控截图）+ console/DOM 摘要 | 静态锚定原 `Session`/`Proc`，经 `StagedBlob` → `BlobRef` 持久化后附入草稿 |
| **Touch ID / Keychain 安全确认** | `SignedApproval` / 一次性 `SecretRef` | 唤起宿主独占 `SecuritySurface`：在线持租宿主重新复核请求仍待决、摘要一致且未过期后原子写入 `approvals/dec/<id>`；离线端仅将签名意图写入 `Inbox`；新增 Secret 在 `Secrets` 卷提交使 `SecretRef` 可消费后才向请求方回报成功 |

---

## 5. Slice 4：Octara 内置真交互 VT 终端窗格（基于 `octoii-term`）

升级现有只读去 ANSI 的 [terminal.rs](../../crates/octoii-ui-views/src/views/terminal.rs)，使单窗口内同样拥有完整终端体验：

1. **共享同一套受鉴权 `octoii-term` 底座**：GUI 终端窗格作为 `octoii-term` 的普通受控 `Viewer`，与外部 Ghostty 的 `octoii proc attach` 共享同一个 `octoii-term-holder` 进程，遵循完整的 `Observer`/`Controller` 与 `(attachment_gen, owner_epoch)` 写入校验。
2. **零拷贝 GPU 渲染**：消费 `octoii-term` 的 Rex 三层接入（首屏快照 + 经 OSC 52 过滤的实时字节流 + 后台 scrollback 分页），经 Octara `ExternalTextSource` / `ExternalExtentSource` 零拷贝送入 Metal 渲染，各窗格独立保有滚动位置与文本选区。
3. **Peek 浮层与无损脱离**：
   - 点击侧栏中后台子 `Proc` 先在轻量 **Peek 浮层**中即时打开查看/交互，按一键晋升为正式 Split Pane；
   - 关闭 Pane 或切换 Tab 仅触发 `octoii-term::detach(viewer_id, attachment_gen)`（绝不杀进程），结束进程永远是显式的 `Kill`。

---

## 6. iOS 移动控制塔协同

延续 [UI_DESIGN.md §8](../UI_DESIGN.md) 的两级原生导航栈，全面适配 `Workspace → Session → Proc` 与 `Inbox` 离线协议：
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

### Slice 4 退出门禁（内置真 VT 终端、全混合图层与四步故障投影）
1. **参考硬件渲染基准（区分默认参数与实测承诺）**：复用 M4B `FrameTelemetry`，在参考 Apple Silicon 桌面设备上验证 Stage 视图切换与 Follow 跟随 p95 < 20 ms，以及内置 VT 终端在高速刷屏基准（如 `cargo test` / spinner）下的流畅帧率与零 UI 阻塞。
2. **混合窗口 `ui shot` 与 `init.ts` 权限隔离验收**：
   - 构造同时包含受控 `Browser`、未授 `terminal:capture` 的普通终端、另一 `Session` Pane、正在展示的 `SecuritySurface` 与 `Redacted<T>` 哨兵的混合窗口，明确断言每个获权 Pane 可出现的像素范围，验证未授权终端、未知图层与采样敏感背景的缓存纹理全部被排除；
   - 验证未经宿主授权的 `init.ts` 配置重载被拒绝，且脚本注册快捷键无法绕过 `Gate` 触发高权动作或替代生物审批。
3. **四步黄金故障 UI 投影**：在「手机离线签批 → 主控失租 → Hub GC → 反向重连」全过程中，验证手机与桌面 UI 始终将未确认意图标为「待主控处理」，过期条目记为 `Expired` 且不误显为已执行。
