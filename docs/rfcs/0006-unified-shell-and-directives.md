# RFC-0006：基于 Octara 0.7 的统一单壳 UI、生成式 Directive 与终端伴侣规格（Phase 5A M3–M4）

- **状态**：Accepted（交由 M3A / M3B / M4 分步实施）
- **日期**：2026-12-06
- **渲染基线**：`octara* 0.7.0`（含 `octara-kit`、`octara-markdown`、`octara-modules`、`octara-host-native`、`octara-host-tui`、`octara-tui-kit`、`octara-render-metal`）
- **前置基线**：`main` `e7ab763`（M0–M2.5 + RFC-0005 + 全栈 PQC-3）
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md) · [RFC-0005](0005-architecture-simplification-and-unification.md)

---

## 0. 核心铁律

1. **零兼容、零遗留、零垫片**：M3A 直接用单一原生壳彻底取代旧的 `crates/octoii-ui/src/{workbench.rs, stage.rs, entry_view.rs, display_scene.rs}` 以及 `workbench_model` / `app_with_display` 旧命名，不保留双壳切换、不保留 `#[deprecated]` 过渡壳或兼容 re-export。
2. **第一版 100% 纯用 `octara 0.7.0` 默认主题与默认行为**：
   - 不加自定义主题选择器、不加自定义材质/毛玻璃开关、不覆盖 `octara-kit 0.7.0` 默认颜色/字体/圆角/动效/控件度量、不手写自研浮层定位或自定义配色系统；
   - 桌面壳、组件、浮层、Markdown、CLI TUI 全部直接吃 `octara 0.7.0` 开箱默认主题与默认行为，先做完干净利落的第一版，后续精调阶段再按需开放主题与视觉微调。
3. **领域命名纯粹性与安全红线**：全仓零参考产品名；安全与分层边界（`check_layers.py --slice3-exit`、Zone A–C、`aarch64-apple-ios` 交叉编译、`Gate`、宿主独占 `SecuritySurface` + `.sensitive()`、`PaintedCapture` 逐 Block 权限交集、Agent `focus = false` 礼仪）不得降级。

---

## 1. `octara 0.7.0` 底座与核心架构收口

### 1.1 依赖升级与纯默认视觉策略
- 根 `Cargo.toml` 将全部 `octara*` 依赖统一升至 **`0.7.0`**（`octara`、`octara-kit`、`octara-markdown`、`octara-modules`、`octara-host-native`、`octara-host-tui`、`octara-tui-kit`、`octara-inspect`、`octara-render`、`octara-render-metal`、`octara-pipeline`）；
- `crates/octoii-ui` 严守零 OS 依赖边界（`aarch64-apple-ios` 绿通，绝不开 `octara-tui-kit/pty`）；
- `apps/octoii-desktop` 保持启用 `octara-modules` 的 `platform / biometrics / haptics / secure-store / webview / notifications / desktop-shell`；
- **纯默认视觉**：
  - 桌面端直接使用 `octara 0.7.0` 默认 `Theme`（自动跟随系统 Light/Dark 与系统强调色）、默认 `build.window_chrome()`、`OverlayExt` 与 `octara-kit` 默认控件；
  - 桌面内嵌的 **`octoii-term` 终端 ANSI 16 色 / 前景 / 背景 / 选区**直接由当前默认 `octara 0.7.0` `Theme` 派生，保证与桌面壳视觉零割裂，但不额外引入自定义终端主题配置；
  - CLI Inline TUI 直接使用 `octara-tui-kit 0.7.0` 默认主题。

### 1.2 三层空间模型 × 两层执行模型（去 `TabId` 双重身份）
- **空间组织只有 3 层**：`Host` → `Workspace`（按目录的纯投影分组） → `Session`（内部是一棵 `SplitTree<Pane>`）；
- **执行与内容只有 2 层**：`Proc`（后台活进程，独立于 UI 生死） + `Block`（可寻址内容单元：`Terminal / Agent` 绑定 `Proc`，其余绑定文件/Diff/Artifact/Scene/URL）；
- **1 打开的 `Session` = 顶栏 1 个 Tab = 侧栏 1 条目**：彻底移除 `TabId`，窗口本地状态仅维护 `open_sessions: Vec<SessionId>` 与 `active_session: Option<SessionId>`，消除 `TabId ↔ SessionId` 双向同步状态；界面文案仍自然向用户称呼为“项目 / 标签页 / 窗格”。

### 1.3 状态所有权硬边界、命名空间化 Action 注册表与配置健壮性
1. **严格状态归属（Daemon-owned vs Client-local）**：
   - **`octoii-daemon` 拥有（事实源）**：`Proc` 生命周期、`RunBuffer / ProcEntry`、`MountedBlock` / `Session` 布局、Approval 状态机、Host 元数据与远程同步状态；
   - **Client 本地拥有（绝不回写污染 Daemon）**：焦点 Pane、Zoom 放大态、Peek 抽屉、`ChromeMode`、Radar 过滤开关、`PaneScrollState`、本地窗口几何；多窗口与 CLI Inline 并发附着同一 Session/Proc 互不干扰。
2. **单一可自省 `Action` 注册表与所有权前缀**：
   - `ActionMeta`（`id / title / category / summary / keywords / shortcut / source`）作为 Command Palette、快捷键派发、`octoii ui action <id>` CLI、以及 Phase 5B `octoii-script`（`init.ts`）与系统自动化入口的**唯一真源**；
   - 动作 ID 前缀与状态所有权严格对齐：
     - **Client-local（0 RTT）**：`chrome.*` / `pane.*` / `peek.*` / `picker.*` / `radar.*` / `selection.*`
     - **Daemon-owned（`octoii/v1`）**：`session.*` / `proc.*` / `block.*` / `approval.*`
3. **快捷键来源追踪与配置热重载 Last-Known-Good 契约**：
   - 每条快捷键绑定携带来源标记（`BindingSource::{Default, Preset, UserConfig { line }}`），为 `octoii keymap` 来源/冲突诊断打底；
   - 后续配置与脚本热重载遵循 **Check-then-Swap**（校验失败保留 Last-Known-Good 并给出非阻断诊断提示，脚本批处理失败整体回滚）。

### 1.4 命名收口清单（M3A 一次性落地，零旧名残留）
- `workbench_model` → **`model`**（位于 `crates/octoii-ui/src/model/`），彻底移除 `workbench` 命名；
- `app_with_display` → **`app`**；
- `ChromeMode::Stage` → **`ChromeMode::Focus { follow }`**（三个互斥值：`TopTabs / Sidebar / Focus`）；
- `toolbar.toggle_layout` / `toolbar.set_layout` → **`chrome.toggle_layout`** / **`chrome.set_mode`**；
- `tabs.overview` / `tabs.new` → **`session.overview`** / **`session.new`**；
- `AgentModePreset`（`Plan / Ask / Auto / Bypass`）→ **`RunMode`**（**`Plan / Ask / Auto / Full`**，与 `octoii-core::AccessMode::Full` 一一对齐，不再误用 `Bypass`）；
- `display_scene.rs` → 收进 **`surface/scene.rs`**，清零最后的 `display_*` 文件名。

---

## 2. `crates/octoii-ui` 单壳 5 模块架构（M3A）

彻底删除旧 `workbench.rs`、`stage.rs`、`entry_view.rs`、`display_scene.rs`，收口为极简扁平结构：

```text
crates/octoii-ui/src/
  ├── lib.rs         # pub fn app(mount: WindowMount) -> octara::AppDefinition
  ├── model/         # 纯无头 Shell 模型：SplitTree / ChromeMode / Overlay / Radar 纯投影 / ActionMeta / RunMode
  ├── chrome/        # 唯一极薄窗口壳：融合顶栏、互斥侧栏、分屏画布、OverlayExt 挂接（100% Octara 0.7 默认风格）
  ├── surface/       # 3 个正交基元：vt（octoii-term）/ doc（Agent 流 + 统一 DocBlock 卡片：Diff·File·Artifact·Scene）/ browser（WebView）
  ├── picker.rs      # 唯一受控原生 QuickPicker（AllTabs / Radar / ⌘K / ⌘P / ⇧⌘P）
  └── approval.rs    # 通用 Approval 视图与宿主独占 SecuritySurface（.sensitive() 隔离）
```

### 2.1 `chrome`：原生窗口壳与空间秩序
1. **单层融合顶栏（直接用 `build.window_chrome()` + `window_drag_region(true)`）**：
   - 自动避让原生 macOS 交通灯，零手写边距微调；
   - **3 种互斥 `ChromeMode`**（绝不叠双导航）：
     - `ChromeMode::TopTabs`（默认）：左键触发 `Overlay::AllTabs`（含一键切侧栏 `⇧⌘S`）；中部 Session 标签条（显示程序/Block 图标，含阻塞项时原位显示阻塞状态点与摘要）；右侧固定 3 个按钮：**雷达（`⌘.`，带红点/计数）**、**命令面板（`⇧⌘P`）**、**新建（`⌘T`）**；
     - `ChromeMode::Sidebar { collapsed, radar_only }`：左键 `⌘/` 展开/收起；按 **`Host → Workspace → Vec<NavItem>`** 3 层列出，**不设独立置顶 `Blocked` 专区**；点雷达（`⌘.`）时保持 `Host → Workspace` 分组骨架不变，原地过滤活跃雷达项（`Blocked / Error / Working / Done`）并隐藏空组；
     - `ChromeMode::Focus { follow }`：隐藏顶栏标签条与侧栏，画布占满窗口 + 轻量 `Follow` 开关（同一棵 UI 树，切换零重载）。
2. **分屏画布与极简 Pane Header**：
   - 使用 `octara 0.7.0` 默认面板/分屏容器与默认语义色；
   - 统一极简 Pane Header：左 `[图标] 标题 · 短目录/分支`，右 `垂直分屏 / 水平分屏 / Zoom / 关闭`（Tooltip 标注快捷键）；
   - **唯一主点击语义**：顶栏、侧栏、AllTabs 或 Radar 中点击任意项直接切到对应 Session 并聚焦该 Pane；无 Pane 的后台 SubProc 或正文 `Cmd-click` 活地址打开 **`Peek`**（`edge_sheet(SheetEdge::Trailing)`），支持一键提升为 Split/Tab（`⌘↩`）；`Esc` 严格按 **`Overlay → Peek → Zoom`** 逐层收起。
3. **声明式浮层挂接（100% 走 `octara-kit 0.7.0` `OverlayExt` 默认行为）**：
   - `.popover`：`AllTabs`、`Radar`、`RunMode` / 模型选择菜单；
   - `.sheet`：`QuickPicker`（`⌘K / ⌘P / ⇧⌘P`，窄屏/iOS 自动采用框架默认自适应行为）；
   - `.edge_sheet(Trailing)`：`Peek` 抽屉；
   - `.sheet` + `.sensitive()`：宿主独占 `SecuritySurface`（含 Touch ID 确认；高危确认禁止裸 `Space/Enter` 误触，需显式点击、`⌘↩` 或 Touch ID）。
4. **交互铁律**：
   - `⌘T` / `+` 零弹窗秒开（继承焦点目录与 `WorkspacePrefs`）；未命名 Session 自动跟随首个活跃目录；
   - 关闭窗口 ≠ 杀进程；`⌘W` 关闭空闲窗格直接移除，关闭 `Working / Blocked` 活跃窗格默认 **Detach 留后台** 并压入 16 步 `closed_history`（`⇧⌘T` 秒恢复）；
   - 后台 Pane 进入 `Blocked / Error / Done` 绝不抢焦点，仅更新雷达并触发 `octara-modules::notifications` 系统通知；
   - `⌘A` 智能全选（普通终端选屏+scrollback，`alt-screen` 仅选当前屏）。

### 2.2 `surface`：3 个正交渲染基元 + 统一 `DocBlock` 复用
1. **VT 终端基元（`BlockKind::Terminal`）**：挂载 `octoii-term`（`ghostty-vt`），调色板直接由当前默认 `octara 0.7.0` `Theme` 派生；保持显式焦点与控制权边界。
2. **文档与 `DocBlock` 基元（`BlockKind::Agent` + `Diff` / `File` / `Artifact` / `Scene`）**：
   - **统一可嵌入内容层（`DocBlock`）**：`Diff / File / Artifact / Scene` 与 M3B 的 Markdown Directives 共用同一套渲染函数——在 `Agent` 消息流中内联呈现、点开进 `Peek` 抽屉、提升为独立分屏 Pane 全是同一个组件，消除三套重复实现；
   - **`BlockKind::Agent`（零聊天气泡，极简紧凑文档流）**：
     - 用户消息：紧凑背景条（`> ...`）；
     - `EntryBody::Reasoning`：运行中单行摘要，完成后折叠为 `▸ Thinking (1.4s)`；
     - `EntryBody::Action(ProcAction)`：紧凑树状行——连续只读 `InspectOp` 自动合批为 `• Explored N files`；`FileEdit` 复用 `DocBlock` 内联红绿 Diff（点击路径开 `Peek`）；失败 `Command` 仅展开尾部报错；
     - `EntryBody::Message`：`octara-markdown 0.7.0` 默认流式渲染，原生划词 `Cite (⌘L)` 绑定 `AnchoredDraft`，并通过 `BlockSlotRenderer` 挂载第 3 节的 6 个 Directive；
     - `EntryBody::Interaction`：Pane 现场内联呈现审批/提问（高敏由宿主 `SecuritySurface` 就地滑出）；
     - **智能粘底滚动（`PaneScrollState`）**：停底追流，用户上滚即锁位，仅浮出轻量 `↓ Jump to bottom`；
     - **贴底极简 Composer**：1 行自适应输入框（`/` 补全 + `AnchoredDraft` 引用条）+ 下方 1 行底标：
       - 左：`RunMode` 胶囊（`plan / ask / auto(默认) / full`，**同时支持 `⇧Tab` 循环与点击 Popover 一步直选**，`full` 带语义警示色，始终遵守 `Gate` 硬边界）；
       - 右：`provider · model · effort · ctx%`（点击 Popover 切换，按 Workspace 记忆）。
3. **受控 WebView 基元（`BlockKind::Browser`）**：接入 `octara-modules 0.7.0::webview` 实现真交互预览，严守预览清单注册、`preview:capture` 与 `PaintedCapture` 逐 Block 权限交集红线。

### 2.3 `picker`：唯一受控原生 `QuickPicker`
- 统一结构：`[可选前缀胶囊] 搜索框 + 分组结果列表 + 键盘上下/回车/Esc`；
- 一次实现承接 `AllTabs`、`Radar`（`Host → Workspace`）、`⌘K`、`⌘P`、`⇧⌘P`，并预留 `octoii.ui.pick(...)` 纯数据协议给 Phase 5B `octoii-script`。

---

## 3. Markdown Directive 生成式 UI 规格（M3B）

100% 复用 `octara-markdown 0.7.0` 原生 `BlockSlot::Directive { id, placement, name, attrs, body: ReadSignal<Arc<str>>, is_complete: ReadSignal<bool> }` 与 `surface/doc` 的统一 `DocBlock` 组件。全部采用默认 `octara 0.7.0` 语义 Token，不注入自定义主题样式。

| Directive | 语法 | 桌面 GUI 原生渲染（纯 Octara 默认） | 终端 Inline TUI 降级（M4） |
|---|---|---|---|
| `:::metrics` | `label \| value \| delta/status`（逐行） | 默认语义卡片网格 | `key_value_view` / 紧凑对齐行 |
| `:::chart` | `:::chart kind=bar\|line\|spark title="..."`<br>`label \| number`（逐行） | 原生 Octara 矢量柱/折线/Sparkline 图 | `sparkline` / Unicode 柱图 |
| `:::diff` | `:::diff path="..."`<br>unified diff | 复用 `DocBlock` 内联红绿 Diff + 点开 `Peek` | `diff_view` |
| `:::choice` | `:::choice id=c1 mode=single\|multi title="..."`<br>`- [key] 文案` | 原生选项卡片 + 确认发送条（单选可双击直发，支持补充一句）；回复后按 `(entry_key, id)` 冻结为只读 `✓ 已选` | 上下选 + Enter 回填确认 |
| `:::ref` | `:::ref proc="p7"` 或 `block="..."` | 带状态点的活胶囊，点击直开 `Peek` | 地址 + 状态摘要 |
| `:::scene` | `:::scene title="..."`<br>`octara.scene/1` JSON | 复用 `surface/scene.rs` 经 `check_static_packet` 渲染 | 文本摘要 / 提示桌面查看 |

**安全与容错硬边界**：
- `:::approval`、`:::secret`、`:::auth` 永不注册为特权组件，一律退化为普通文本；所有审批与凭证采集仅认 `ProcKernel` 发出的 `InteractionPrompt` + 宿主 `SecuritySurface`；
- `:::choice` 仅组织普通用户回复，绝不直调 `Syscall` 或绕过 `Gate`；
- 除 `:::scene` 受限调色板外禁止注入任意色彩/字号；单条消息最多 8 个 Directive、单块上限 16 KiB；未闭合流式逐行渐进，解析失败或超限时静默降级为带标题代码块。

---

## 4. 终端 Inline 伴侣与零 Hook 标准协议补强（M4）

1. **`apps/octoii-cli`（基于 `octara-host-tui 0.7.0` inline + `octara-tui-kit 0.7.0` 默认主题）**：
   - `octoii proc watch` / `octoii agent` 采用 **`Inline` 主屏流式模式**（不抢 `alt-screen`，保留终端原生回滚、划词复制与 `Cmd+F`）；
   - 已提交 `ProcEntry` 顺序写入原生 scrollback，仅底部活区局部差量重绘（运行中 `thinking_block` / `ProcAction` 状态、`approval_bar`、`composer`），并复用第 3 节 6 个 Directive 的 TUI 降级渲染器；
   - PTY 唯一由 `octoii-term` 提供（不开 `octara-tui-kit/pty`），同时清零 M1 遗留的 2 条 CLI 未使用依赖告警。
2. **`octoii-term` 独立仓零 Hook 标准 OSC 补强**：
   - 坚持 **零 Hook（不改 `~/.claude` / `~/.codex` / `~/.zshrc`）+ 绝不正则猜屏**；
   - 在现有 `OSC 7501 / 7577 / 0 / 2 / 7` 基础上，于独立仓 `octoii-term` 补齐标准 **`OSC 9 / 9;4`**、**`OSC 777`** 与 **`OSC 133`**，发布新版后接入主仓并映射到 `model::RadarStatus`。

---

## 5. 分步里程碑与 Phase 5B 延后演进

- **M3A（`octara 0.7.0` 升级 + 纯默认单壳原生桌面 UI + 命名收口）**：
  - 全仓 `octara*` 升至 `0.7.0`；
  - 落地 1.4 全部命名收口与去 `TabId` 收敛；
  - 彻底删除 `workbench.rs`、`stage.rs`、`entry_view.rs`、`display_scene.rs`，落定 `model / chrome / surface / picker / approval` 纯默认单壳 + 共享派生终端色 + `Browser` 真 `webview` + 后台系统通知；
  - 验收：全仓测试、`octoii-desktop` `native_smoke`、`aarch64-apple-ios`、`check_layers.py --slice3-exit`、严格 Clippy 与 fmt 全绿。
- **M3B（6 个流式 Markdown Directive）**：
  - 挂载 `BlockSlotRenderer` 实现 `metrics / chart / diff / choice / ref / scene` 流式渲染、冻结态、特权伪造拒绝与静默降级单测；验收：全仓测试 + 快照回归全绿。
- **M4（CLI Inline 伴侣 + `octoii-term` 标准 OSC）**：
  - 落地 `octoii proc watch` / `octoii agent` Inline 模式并清零 CLI 告警；`octoii-term` 补齐标准 OSC 并接入主仓雷达。

### Phase 5B 延后演进（明确不阻塞 M3–M4）
- **视觉与主题精调**：在第一版跑顺后再按需开放自定义主题预设、正交 `chrome_surface` 与细节打磨；
- **配置与脚本自动化**：继续复用已集成的 `octoii-script`（QuickJS-NG + `swc_ts_fast_strip`），落地 `init.ts` 加载器、`octoii config check`、`octoii keymap` 与 `octoii.d.ts`；
- **`octoii/v1` `describe` 自描述能力协议**：统一暴露 Block 能力表、Action 与 Directive schema，自动生成 `octoii --skill`；
- **类型化 `OSC 7577` 恢复信任规则**与 **macOS Dock / AppleScript / App Intents 统一 Action 桥接**。
