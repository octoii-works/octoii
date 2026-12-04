# RFC-0004：Octara Display Server（`octoii ui`）与终端双向联动规格

- **状态**：Proposed（配套 [RFC-0001](0001-agent-os-proc-kernel.md) 与 [RFC-0003](0003-octoii-term-spec.md) 子规格；不改动当前 v4 代码）
- **日期**：2026-12-04
- **协议基线**：`octoii/ui/v1`（零历史包袱，全套初始化 `v1` 基线）
- **关联文档**：[UI_DESIGN.md](../UI_DESIGN.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0003](0003-octoii-term-spec.md)

---

## 1. 定位：从「封闭聊天 App」升格为「OS 图形显示服务器」

在 Agent-OS 架构中，不再争论「TUI 还是 GUI 当主界面」——**`ProcKernel` 永远无头常驻，Octara GUI 是这个 OS 的图形显示服务器（Display Server / Window Manager）**，与外部终端（Ghostty / tmux / SSH）、轻量伴侣 TUI 及 iOS 移动端共享同一套 `octoii-daemon` + `StateStore`（`siphon-sdk`）+ `octoii-term`。

### 职责互补
- **终端 / CLI / 伴侣 TUI**：承接高频键盘流、shell 管道组合、SSH 远端操作与秒级进程调度。
- **Octara Display Server（macOS 原生 120Hz Metal + iOS）**：专攻终端天生吃力的 **6 大高带宽视觉与安全面**：
  1. **Browser**（网页/本地服务实时预览、DOM/console 调试）
  2. **Diff / Changes**（代码改动审阅与行级评论）
  3. **Files**（文件树、大文件与图片/PDF 浏览）
  4. **Artifacts & `ScenePacket`**（长文档共创排版与 120Hz 原生图表）
  5. **真交互 VT 终端窗格**（基于 `octoii-term`，与外部终端共享同一活进程）
  6. **宿主独占 `SecuritySurface`**（Touch ID / Face ID 生物审批与 `Redacted<T>` 凭证录入）

视觉美学、零分割线 Glass 层次、四条对齐轴与 120Hz Metal 预算严格沿用 [UI_DESIGN.md](../UI_DESIGN.md)。

---

## 2. 桌面双运行形态：Full Workbench 与 Stage 视觉伴随模式

两种形态共享同一套 `Workspace → Session (Tab) → Split Pane Tree` 模型，可随时一键切换（`stage.toggle`）：

| 形态 | 适用场景 | 窗口排布 |
| --- | --- | --- |
| **Full Workbench（完整工作台）** | 单屏一体化使用、多任务全局审阅、桌面端主导操作 | 左侧栏（顶部动态 **`Blocked`** 分组、Pinned、Workspace 分组；单进程 `Session` 隐式折叠为单行，多进程可展开查看子进程树）+ 任意平等分屏树（可自由混排 `Proc` 结构化流、`octoii-term` 真终端、`Changes`、`Files`、`Artifact`、`Browser`） |
| **Stage 视觉伴随模式（Slice 1 优先落地，落实 `D-6`）** | 习惯主力停留在 Ghostty / Neovim / tmux / 伴侣 TUI，需要纯净视觉面辅助审阅 | **隐藏侧栏与对话流，100% 面积专供 `Diff / Files / Artifact / Browser / ScenePacket`**；支持 **Follow 模式**（自动跟随终端中当前活跃的 `Session` / `Worktree` 同步切换视觉内容，零手动找项目/找文件） |

---

## 3. 受控 Display Server 命令面（`octoii ui`，协议 `octoii/ui/v1`）

命令通过本地 UDS（`0600`）路由至当前运行的 Octara 宿主实例（绝不重复拉起新进程），并统一经过 `Syscall` + `Gate` 校验 `ProcToken` 与 `ToolAccess`（参考 `herdr-app` 的清晰分层，但施加 Octoii 的安全围栏）。

### 3.1 命令契约表

| 命令 | 参数与行为 | 授权与安全要求 |
| --- | --- | --- |
| `octoii ui ls` | 返回当前所有窗口 → `Session` → `Split Pane` 树结构（含 `pane_id`、`view_kind`、`session_id`、`proc_id`、`focused`） | `view:read`（只读） |
| `octoii ui status` | 返回窗口模式（`full \| stage`）、`follow` 状态、当前焦点 Pane、缩放状态与扩展错误 | `view:read`（只读） |
| `octoii ui open <kind>` | `<kind>`: `diff \| files \| artifact \| browser \| scene \| html \| proc`<br>选项：`--session <id>`、`--target <ref>`（文件路径/行号、Artifact ID、URL、Proc ID）、`--place right \| down \| replace \| peek`、`--focus true \| false` | `view:write`；**Agent 调用默认强制 `focus = false`**（落实 `D-5`） |
| `octoii ui focus <id>` | 聚焦指定 `pane_id`、`session_id` 或 `proc_id` | 仅人类 CLI 或用户显式指令触发 |
| `octoii ui do <action> [json]` | 执行受控窗口/布局命令：`pane.split`、`pane.swap`、`pane.zoom`、`pane.close`、`pane.balance`、`stage.toggle`、`stage.follow` | `view:write`；Agent 调用默认 `focus = false` |
| `octoii ui shot [path]` | 导出当前窗口或指定 `--pane <id>` 的全像素渲染 PNG 并返回绝对路径与尺寸，供 Agent 视觉自检 `Artifact` / `ScenePacket` / `Browser` | `Artifact/Diff/Files/ScenePacket` 需 `view:read`；**`Browser` 单独要求 `preview:capture` 且仅限受控 preview tab** |

### 3.2 四条安全与体验硬约束
1. **焦点礼仪（绝不抢键盘）**：Agent 通过 `Syscall` 调 `octoii ui open / do` 时默认 `focus = false`（仅静默更新 Stage 面板或在侧栏轻提示）；人类在终端主动敲 CLI 默认 `focus = true`。
2. **`ui shot` 强制隐私遮罩**：截屏在宿主合成层执行，**硬性剔除或遮罩一切 `SecuritySurface` 与 `Redacted<T>` 区域**；绝不允许截屏捕获任何生物认证卡片、Vault 输入框或未授权的普通用户浏览器窗口。
3. **无未授权弹窗阻塞**：Agent 调用 `ui` 命令若缺少必填参数或权限不足，直接返回结构化错误 JSON 并退出非零，绝不弹交互对话框卡住后台任务。
4. **统一脚本与可控扩展边界（不引入 Lua，也不引入 Herdr 式无沙盒 JS Mods）**：
   - 全 OS 仅保留 **`octoii-script`（QuickJS-NG v0.18.0，擦除式 TS/JS + 自动生成 `octoii.d.ts`）** 一套脚本引擎：用户本机快捷键、布局编排与受控调色板（`octoii.ui.input` / `octoii.ui.pick`）直接写 `~/.config/octoii/init.ts`；
   - Agent 与社区扩展的自定义视觉面板统一走声明式 **`ScenePacket`（`octara.scene/1`）** 与沙盒化 `octoii-script`，严禁扩展代码直接执行任意宿主进程或覆盖 `SecuritySurface`。

---

## 4. 终端 ↔ Display Server 双向联动协议

### 4.1 终端 / 伴侣 TUI → Display Server（正向推视觉）
- **单键直推**：在伴侣 TUI 或 `octoii` 终端会话中按单键（如 `d` 开 Diff、`f` 开 Files、`a` 开 Artifact、`b` 开 Browser、`p` 打开终端 Peek），直接向当前 `Session` 触发 `octoii ui open`。
- **智能链接识别**：终端文本中出现 `src/foo.rs:42`、`octoii-artifact://<id>`、`http://localhost:<port>` 或 `<host>/<proc_id>` 时，支持快捷跳转或 Cmd+点击直接拉起对应视觉 Pane / Peek。
- **Follow 自动跟随**：Stage 模式开启 Follow 后，在终端或伴侣 TUI 切换 `Session` / `Worktree`，`octoii-daemon` 发布 `ActiveContextChanged` 热事件，Stage 窗口即时切到对应工作现场的 `Changes / Files / Artifact`。

### 4.2 Display Server → 终端 / Proc（反向回流上下文与决策）
双向闭环的核心是「**GUI 里做完视觉审阅，结果零复制粘贴流回当前 `Proc`**」：

| GUI 动作 | 回流载体 | 目标归属与投递行为 |
| --- | --- | --- |
| **Changes 行级评论** | 结构化 `ReviewFeedback { path, lines, comment }` | 写入当前 `Session` 活跃 `Proc` 的暂存草稿区（`DraftStaging`），或一键 `Send N comments` 直接执行 `proc.send` |
| **Artifact / Files 划词 `Cite`** | 带精确来源锚点的 `QuotePart { source, range, excerpt }` | 通过 Liquid Glass `[ Cite  Copy ]` 条写入当前 `Session` 暂存草稿区，终端/伴侣 TUI 输入框立刻可见并可补充说明后发送 |
| **Browser 调试抓图/报错** | `ArtifactId`（受控截图）+ console/DOM 摘要 | 附加到当前活跃 `Proc` 的草稿或直接发送 |
| **Touch ID / Keychain 安全确认** | `SignedApproval` / 一次性 `SecretRef` | 终端/TUI 触发的高敏操作自动唤起宿主 `SecuritySurface`，认证通过后经 `Gate` 落盘，终端内阻塞的 `Proc` 立即解阻继续 |

---

## 5. Slice 4：Octara 内置真交互 VT 终端窗格（基于 `octoii-term`）

升级现有只读去 ANSI 的 [terminal.rs](../../crates/octoii-ui-views/src/views/terminal.rs)，使单窗口内同样拥有完整终端体验：

1. **共享同一套 `octoii-term` 底座**：GUI 终端窗格只是 `octoii-term` 的一个普通 `Viewer`，与外部 Ghostty 中的 `octoii proc attach` 共享同一个 `octoii-term-holder` 进程——随时可在 GUI 内敲键盘，也可在外部终端接管同一进程。
2. **零拷贝 GPU 渲染**：消费 `octoii-term` 的 Rex 三层接入（首屏状态快照 + 实时字节流 + 后台 scrollback 分页），经 Octara `ExternalTextSource` / `ExternalExtentSource` 零拷贝送入 120Hz Metal 渲染，各窗格独立保有本地滚动位置与文本选区。
3. **Peek 浮层与无损脱离**：
   - 点击侧栏或状态流中未占据窗格的后台子 `Proc`，先在轻量 **Peek 浮层**中即时打开查看/交互，按一键可晋升为正式 Split Pane；
   - 关闭 Pane 或切换 Tab 仅触发 `octoii-term::detach`（绝不杀进程），结束进程永远是显式的 `Kill` 动作。

---

## 6. iOS 移动控制塔协同

延续 [UI_DESIGN.md §8](../UI_DESIGN.md) 的两级原生导航栈，全面适配 `Session → Proc` 新模型：
- **根目录**：顶部动态 **`Blocked`** 分组（审批、提问、OSC 7501 `blocked`、配额触顶/预算到达），下方为按 Workspace 分组的 `Session` 卡片（单进程隐式折叠，多进程显示活跃角标）+ 底部快捷派活输入条（可一眼查看 `QuotaTracker` 5h/weekly 余额）。
- **详情页**：支持底部单手拇指栏在当前 `Session` 的各 `Proc`（L1/L2 结构化流、L0 停稳纯文本快照/在线实时终端）与 `Diff` / `Artifact` / `Files` 间丝滑切换。
- **离线与安全**：Face ID 签发 `SignedApproval` 或发指令直接写入 `MailboxStore` 经 Blind Hub 同步至宿主机；即使宿主机休眠，仍可离线查阅 L1/L2 历史与 L0 停稳快照。

---

## 7. 验收门禁

1. **120Hz 渲染与切换延迟**：复用 M4B `FrameTelemetry` 基准；Stage 视图切换与 Follow 跟随 p95 低于 **20 ms**；内置 VT 终端在高速刷屏（如 `cargo test` / spinner 基准）下保持稳定帧率与零 UI 阻塞。
2. **焦点与安全红线测试**：
   - 自动化验证 Agent 调用 `octoii ui open / do` 默认不抢占前台窗口焦点；
   - 验证 `ui shot` 对未授权 `Browser` 拒绝访问，且在携带 `Redacted<T>` 哨兵与打开 `SecuritySurface` 场景下导出 PNG 0 明文泄漏。
3. **核心工作流闭环验收**：
   - Ghostty 跑 `octoii` 启动 `Session` → Stage 伴随窗自动跟随展示 `Diff`、`Artifact`、`Browser` → GUI 写行级评语与划词 `Cite` 回流终端 → Agent 调 `ui shot` 自检 → 关闭 GUI 窗口仅 `detach`、进程零中断。
