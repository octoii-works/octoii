# RFC 0010: Octoii 极简统一设计语言与 UI 全量重构

- **状态**: Approved（已确认，进入 Phase R1 实施；与 [Octara 上游需求提案](./0010-octara-upstream-requirements.md) 并行推进）
- **日期**: 2026-12-07
- **范围**: `crates/octoii-ui`（全量），联动精简 `apps/octoii-desktop` 胶水层与 `docs/UI_DESIGN.md`
- **上游协同**: 与 Octara `0.7.x / 0.8.0` 并行推进（[0010-octara-upstream-requirements.md](./0010-octara-upstream-requirements.md)：SF Symbols + Stroke 细线图标、窗口级外观与 Liquid Glass、原生 `NSMenu`、`octara-kit` 极简光学控件）
- **前置**: [RFC-0006](./0006-unified-shell-and-directives.md)、[RFC-0009](./0009-apple-native-glass-ui-and-settings.md)
- **命名铁律**: 承袭 RFC-0009 §0.1，生产代码、`docs/UI_DESIGN.md`、测试和对外文案严禁出现任何外部产品名；本 RFC 仅以客观光学、排版与软件工程原则立论。

---

## 0. 背景与现状全量审计

### 0.1 动机：从“堆叠特例”转向“极少公理”

经过 Phase 1–5c 迭代，Octoii 已经具备完整的原生桌面能力（多面板分屏、Agent 流与指令块、原生终端、内嵌浏览器、Command Palette、Peek、Approval 安全面、独立 Settings 窗口与视觉 Gallery）。但在真实 macOS Light/Dark 桌面验证与全量代码审计后，两个核心问题同时浮现：

1. **视觉高级感不足的本质，不是缺少装饰，而是缺乏一套极少、严格、无特例的光学与几何法则**：
   - Light 模式下主窗口卡片“融进纯白背景”，缺乏清脆的卡片边界与呼吸阴影；
   - 主窗口与 Settings 窗口使用了**两套极性相反的色板**，导致 Light 模式 Settings 内的分段控件与搜索框近乎隐形；
   - 卡片头部（`8pt`）与卡片正文（`16pt`）左边界错位，浮层弹窗（Edge Sheet、Modal、Popover、Sheet、绝对定位胶囊）各自为战。
2. **代码量与文件数因“局部修补 + Gallery 平行副本”而显著膨胀**：
   - 同一类控件（Command Palette、Composer、Segmented Pill、Diff、Peek Header、Device Setup、状态点）在代码库中存在 **2–4 份平行实现**；
   - 多个逻辑紧密相关的能力被切碎为 20–130 行的小文件，而 `surface/doc.rs` 却膨胀为 2,677 行的单体文件。

**北极星原则（Refined Minimalism / 简约与克制，而非简陋）**：减少视觉元素与代码概念的数量，把每一分工程精力倾注在留存像素的光学层次、比例对齐、排版克制与静默微交互上。

---

### 0.2 现状全量代码盘点（50 文件 / 29,165 LOC）

截至基线提交 `3afae9e`，`crates/octoii-ui/src/` 共 **50 个 `.rs` 文件、29,165 LOC**：

| 模块目录 | 文件数 | 总行数 (LOC) | 核心职责与现状痛点 |
| --- | ---: | ---: | --- |
| `design/` | 12 | 6,540 | 令牌/主题/控件/表面/导航/流/浮层/Composer/Gallery；含大量**仅 Gallery 使用**的平行组件 |
| `chrome/` | 9 | 7,594 | 主窗口布局、分屏、活动中心、浏览器联动、Memory/Schedule 工具页 + 1,714L 测试；重复样板多 |
| `surface/` | 10 | 4,656 | `doc.rs` 独占 **2,677L**（混杂 Composer + Stream + DocBlock + 测试），另含 24L–77L 碎片文件 |
| `settings/` | 9 | 3,408 | 独立 Settings 窗口与 10 个页面；自成一套反极性色板、两级路由、未接线占位能力多 |
| `model/` | 6 | 3,496 | 状态机、分屏树、命令目录、雷达；存在仅测试调用的死 API 与未消费 `HostEffect` |
| `picker.rs` | 1 | 1,168 | 生产 Command Palette + 侧栏导航列表；手写分段胶囊、与 `design/overlays.rs` 重复 |
| `directives.rs` | 1 | 805 | 原生 Markdown 指令解析与校验（与 `octoii-cli` 共享）— **结构干净，无需大改** |
| `approval.rs` | 1 | 651 | `HostSecuritySurface` 安全审批弹窗；裸用 `octara_kit::sheet`/`button`，与设计语言脱节 |
| `lib.rs` | 1 | 51 | Crate 根导出与窗口入口 |
| **合计** | **50** | **29,165** | **可收敛至 ~28 文件，预计净减 ~7,000–8,500 LOC（约 25–30%）** |

---

### 0.3 全量审计定位的 7 大结构性问题

#### 问题 1：Light 模式“无卡片感”的三重精确根因
1. **窗口底色错读 OS 外观（`design/theme.rs:99,130`）**：`window_backdrop` 与 `settings_sidebar_backdrop` 读取 `b.env().color_scheme`（宿主机 macOS 全局外观），而非窗口自身的主题 `Theme::scheme`。在暗色 macOS 上打开浅色 Octoii 窗口时，代码误走 `Dark` 分支（`Canvas.alpha(0.56)`），叠加浅色 `NSVisualEffectView(Sidebar)` 后整体被漂白为 `rgb(255,255,255)`，L0 与白色 L1 卡片完全融合。
2. **外层多余 `.clipped()` 裁掉卡片阴影（`chrome/layout.rs:858`）**：`Shell::pane` 在 `pane_frame_with(...)` 外部再套了一层 `.clipped()`，任何施加在 L1 卡片上的外投影都会在边界处被一刀切掉。
3. **缝隙偏窄 + 头身对齐漂移（`design/tokens.rs:34`, `design/surfaces.rs:201`）**：`PANE_GAP = 6pt` 过紧，难以承托柔和阴影；Pane Header 使用 `8pt` 左右内边距，而下方 Agent Stream / Diff / Changes / Checks / Composer 统一使用 `16pt`，造成全屏可见的 `8pt` 左边界错位。

#### 问题 2：主窗口与 Settings 窗口色板割裂、极性反转
- 主窗口（`design/theme.rs:43-75`）：Light 下白卡浮灰底（`L0=#f0f1f3`, `L1=#ffffff`, `L2=#f5f5f7`）；Dark 下深卡嵌中性灰底（`L0=#242426`, `L1=#18181a`, `L2=#1e1e21`）。
- Settings 窗口（`design/theme.rs:306-310`）：硬编码第二套 `SETTINGS_*` 色板：Light 下反而变成灰卡嵌白底（`CANVAS=#ffffff`, `CARD=#f4f5f7`），Dark 下变成冷蓝黑且极性反转（`CANVAS=#0c0e13`, `CARD=#171a21`）。
- **直接后果**：放入 `grouped_card`（`#f4f5f7`）里的标准控件都以 `ColorToken::Elevated`（`#f5f5f7`）为底，`ΔR = 1`，Light 下 `segmented_pill`、`inline_stepper`、`frameless_search`、`device_option` 和 tag pill 几乎隐形。
- **几何漂移**：主窗口侧栏 `228pt` / 顶栏 `42pt` / `traffic_light_offset: Some(16, 14)`；Settings 侧栏 `210pt` / 顶栏裸值 `40pt` / `traffic_light_offset: None`；Gallery 又硬编码顶距 `48pt`。

#### 问题 3：浮层系统分裂为 7 套不统一实现，且存在 3 处暗色主题硬编码 Bug
全库存在 7 种互不兼容的浮层挂载方式：
1. `overlay_target` + `LayerPolicy::modal`（Command Palette）
2. 3 处重复手写 `PopoverState::controlled`（`chrome/activity.rs:66`、`chrome/layout.rs`、`picker.rs`）
3. `edge_sheet`（Peek 右侧贴边抽屉 —— 贴边切角与 `16pt` 窗口/卡片圆角产生三重嵌套冲突）
4. `OverlayExt::sheet`（`approval.rs:427` 安全审批，裸用 `octara_kit::button`）
5. 局部 `popover`（`surface/doc.rs`、`surface/model_menu.rs`、`settings/mod.rs::choice_menu`）
6. 裸 `.absolute()` 浮空条（`Jump to latest`、`Cite | Copy`、`CompletionMenu`）
7. 静态 `floating_panel` 封装 —— 且 **`chrome/layout.rs:431`、`chrome/activity.rs:77`、`picker.rs:485` 三处硬编码传入 `prefs.design_theme(ColorScheme::Light)`**，在 Dark 模式下传入了错误的 `DesignTheme`！

#### 问题 4：Gallery 与生产“双轨平行实现”
以下组件在 `design/` 中仅服务 `gallery.rs`，生产代码却在别处重写了一遍：
- `design/overlays.rs:32-215` `command_palette_view`（仅 Gallery） vs `picker.rs:474-541,986-1168`（生产）
- `design/overlays.rs:443-543` `device_setup_card` / `pairing_fixture`（仅 Gallery） vs `settings/pages/hosts.rs:44-108` + `settings/pairing.rs`（生产）
- `design/composer.rs:55-180` `floating_composer`（仅 Gallery） vs `surface/doc.rs`（生产）
- `design/stream.rs:962` `security_surface_card`（仅 Gallery） vs `approval.rs`（生产）
- `design/surfaces.rs:119,438` `pane_frame` / `hover_gap_handle`（仅 Gallery） vs `pane_frame_with` / `resizable_gap_handle`（生产）
- `design/controls.rs:178-324` `segmented_pill` 与 `segmented_pill_custom` 重复 ~60 行，而 `picker.rs:686-729` 又手写了第三份 `chips` 分段胶囊。

#### 问题 5：`surface/doc.rs` 上帝文件（2,677 LOC）与跨文件逻辑重复
- `surface/doc.rs` 集成了 Composer 状态机与视图、`@`/`/` 补全、Agent Stream 渲染、Mounted `DocBlock`（Diff / File / Artifact / Changes / Checks）、导出给 `chrome/tools/*` 的 `card()`/`caption()`、以及 712 行测试。
- 关键 UI 模式跨文件重复：
  - Diff 渲染 3 份：`design/stream.rs`、`doc.rs::FileEdit`、`DocBlock::diff_content`；
  - Peek 头部 + `hairline()` 3 份：`chrome/layout.rs:924,1016`、`chrome/tools/mod.rs:363`；
  - 状态色点映射 4 份：`RadarStatus` / `DeckStatus` / `ActivityStatus` / `picker.rs`；
  - `BlockKind -> PhosphorIcon` 2 份且已漂移（`layout.rs` 两处对 `Diff` 分别返回 `FILE_TEXT` 和 `FILE_CODE`）；
  - Settings 徽标容器 2 份：`design/icons.rs:105` vs `design/navigation.rs:312`；`settings/mod.rs:453` `tint()` 重复 `BadgeTone::color()`；
  - 文本模糊搜索 4 份：`settings/search.rs`、`model/command.rs`、`design/overlays.rs`、`model/radar.rs`；
  - Control/bidi 转义 2 份：`approval.rs:341` 与 `apps/octoii-desktop/src/macos/settings.rs:849`。

#### 问题 6：碎片文件与样板代码膨胀
- 极小胶水文件：`surface/vt.rs` (24L)、`surface/mod.rs` (44L)、`surface/scene.rs` (77L，其中 `packet_view` 无调用者)、`design/tokens.rs` (107L)、`chrome/evidence.rs` (109L)、`design/icons.rs` (124L)、`settings/search.rs` (136L)、`settings/pairing.rs` (138L，且从未在 `settings/` 内部调用，仅用于安全弹窗)。
- 为满足 `octara::keyed` 的 `Display` 约束，全库重复手写了 **13 个** dummy `Display` 包装类型（~150 LOC）。
- `WindowMount` 查窗样板在 `chrome/*` 中重复 ~25 次。

#### 问题 7：未接线的壳能力与死抽象
- `settings/model.rs` 中 8 个 `SettingsCapabilities` / 8 个 `SettingsAction` / 5 个字段（`check_updates`、`cli_allowed`、`restore_session`、`workspace_root`、`detach_prompt`、`relay_policy`、`ssh_agent`、`edit_shortcuts`）在生产后端从未实现，均落入 `settings_backend.rs:340` `_ => Err(...)`。
- `design/appearance.rs` 中 `extended_theme_palette` 有 UI 开关却从未参与主题计算；`preview_palette` 0 调用者。
- `model/` 中 `PaneScrollState`、`ChromeMode::left_button`、`SplitTree::layout_spec`、`RadarCounts`、`radar_notifications`、`SelectionExtent` 等仅存在测试引用；`HostEffect` 7 个变体中 5 个在生产未消费；`ChromeMode` 与 `ToolbarLayout` 双状态在每次读取时反复对账（`chrome/layout.rs:218-231`）。

---

## 1. 极简统一设计语言：五大公理（The 5 Laws）

整套 UI（主窗口、所有工作面板、所有浮层弹窗、Settings 独立窗口、Gallery）只服从以下 **5 条正交公理**，不允许任何页面自建平行色板、特例圆角或私自拼接浮层。

### Law 1：三层物理光学模型（L0 Stage → L1 Card → L2 Floating）

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ L0 Stage（窗口底层舞台：原生 Vibrancy + StyleCondition 校准语义底色）       │
│                                                                         │
│  ┌─ Sidebar (L0 透底) ─┐  8pt  ┌── L1 Card（16pt 圆角 + 光学卡片公式）──┐  │
│  │  Workspaces / Nav   │  <->  │  16pt ──> Pane Header（静默，悬停显露） │  │
│  │  (无框、克制呼吸)    │       │  16pt ──> Stream / Diff / Composer   │  │
│  └─────────────────────┘       │                                       │  │
│                                │     ╔═══════════════════════════╗     │  │
│                                │     ║ L2 Floating Modal/Popover ║     │  │
│                                │     ║ 16pt · GlassThick · Z2    ║     │  │
│                                │     ╚═══════════════════════════╝     │  │
│                                └───────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────────────┘
```

#### 1.1 L0 Stage（窗口底层舞台）
- **核心修复**：`window_backdrop` 不再读取 `b.env().color_scheme`（OS 外观），而是通过 `StyleCondition::Light` / `StyleCondition::Dark`（直接解析窗口当前 `Theme::scheme`）决定毛玻璃语义 tint，彻底根除“暗色 macOS 开浅色窗口漂白”问题：
  - **Light Glass**：`WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)` + 校准中性冷灰 tint（`rgb(0xe8eaef).with_alpha(0.58)`，使合成后 L0 视觉落在柔和浅灰 `~#EEF0F3`，与纯白 L1 卡片自然拉开层级）；
  - **Dark Glass**：`WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)` + `ColorToken::Canvas.alpha(0.56)`（`L0 = #232326`）；
  - **Classic / Reduce Transparency**：纯实色 `ColorToken::Canvas`（Light `#EFEFF2`，Dark `#232326`）。
- **主窗口与 Settings 窗口色板大一统**：
  - **彻底删除** `SETTINGS_CANVAS`、`SETTINGS_SIDEBAR`、`SETTINGS_CARD` 三个特例 Token；
  - Settings 窗口复用完全相同的 `L0 Stage`（左侧毛玻璃导航 + 右侧 L0 背景承载白色 L1 `grouped_card`；Dark 下 L0 舞台承载深色 L1 `grouped_card`）；
  - 结果：Light 下 `grouped_card`（`#FFFFFF`）浮于柔和灰底（`#EFEFF2`），卡内 `L2` 控件（`#F2F3F6`）对比度立刻恢复清晰；Dark 下全应用色相保持一致的中性曜石灰，零冷蓝割裂。

#### 1.2 L1 Card（工作面板 & Settings 分组卡片）
- **Light 光学卡片公式（立体卡片感的全部秘密）**：
  - 表面填充：`ColorToken::Surface`（`#FFFFFF`），Classic/Opaque 实色高可读；Glass 面板用 `Material::GlassThin`；
  - **1px 极微轮廓线**：`border(hairline(), Color::BLACK.with_alpha(0.075))` —— 给白卡精确的视觉边界，绝不发灰脏；
  - **双层柔和环境阴影**（向 `8pt` 留白槽自然晕散，模拟真实纸面微浮感）：
    - 接触阴影：`BoxShadow::new(0.0, 1.0, Color::BLACK.with_alpha(0.045)).blur_radius(3.0)`
    - 环境弥散：`BoxShadow::new(0.0, 4.0, Color::BLACK.with_alpha(0.045)).blur_radius(14.0)`
- **Dark 光学卡片公式**：
  - 表面填充：`ColorToken::Surface`（`#18181A`，深于 L0 `#232326`，正文对比度 > 13:1）；
  - **极微高光缘（rim highlight）**：`Color::WHITE.with_alpha(0.055)` + 柔和暗影 `BoxShadow::new(0.0, 2.0, Color::BLACK.with_alpha(0.28)).blur_radius(10.0)`。
- **双层卡片节点结构（彻底杜绝阴影被裁切）**：
  ```text
  CardOuter (shape=Concentric, radius=16, shadow + rim/border, NO .clipped())
    └─ CardInner (fill, shape=Concentric, radius=16, .clipped(), background/material)
         ├─ Header (16pt horizontal inset)
         └─ Body   (16pt horizontal inset)
  ```
  同时删除 `chrome/layout.rs:858` 外层冗余 `.clipped()`，确保每个分屏面板和 Settings 分组卡片的柔和阴影完整透出到 `8pt` 留白槽中。

#### 1.3 L2 Floating（悬浮面板、Popover、Centered Modal）
- 唯一原语 `floating_surface(material, body)`：**不接收 `DesignTheme` 参数**，全部由上下文 `Theme` 与 `StyleCondition::Light`/`Dark` 自动解析（直接消灭 3 处 `ColorScheme::Light` 硬编码 Bug）。
- Glass 模式：`Material::GlassThick`（模态/命令面板/菜单）或 `Material::GlassRegular`（轻浮层）+ `Z2` 阴影 + 1px 细描边/高光缘；
- Classic 模式：`Material::Elevated`（Light 下 `ColorToken::Surface`）+ `Z2` 阴影。

---

### Law 2：两大空间韵律（`8pt` 外呼吸 × `16pt` 内对齐）

| 维度 | 令牌 | 数值 | 适用范围 |
| --- | --- | ---: | --- |
| **外呼吸（Stage Margin & Gap）** | `STAGE_GAP` (`PANE_GAP`) | `8pt` | 窗口外边距、侧栏与工作区缝隙、分屏面板缝隙（兼作 8px 隐形拖拽热区）；Compact 模式为 `6pt` |
| **内对齐（Card Content Axis）** | `CARD_INSET` (`SPACE_16`) | `16pt` | **统一所有 L1/L2 内部左右边距**：Pane Header、Peek/Modal Header、Agent Stream、Diff、File、Changes、Checks、Composer、Settings 分组行与分隔线 |
| **顶栏高度** | `TOOLBAR_HEIGHT` | `42pt` | 主窗口与 Settings 窗口完全一致（统一 `traffic_light_offset: Some(Point::new(16., 14.))`） |
| **侧栏宽度** | `SIDEBAR_WIDTH` | `228pt` | 主窗口（可调 `160..=280`）与 Settings 窗口统一基准视觉比例 |
| **间距刻度** | `SPACE_{2,4,6,8,12,16,24}` | 偶数网格 | 清理 `SPACE_20` 等未使用令牌；禁止业务文件裸写魔数像素 |

**对齐铁律**：在任意工作面板中画一条距离卡片左边缘 `16pt` 的垂线，Pane Header 标题图标、消息正文、代码块边缘、Diff 文件名、Changes 行左缘、Composer 输入框左缘必须**精确落在同一条线上**。

---

### Law 3：两种几何形态（`16pt` 卡片 × `Capsule` 控件）

1. **所有容器面统一 `16pt` 同心圆角（`CARD_RADIUS = 16`）**：
   - 工作区 Pane、Settings Grouped Card、Composer 容器、Centered Modal、Anchored Popover、Inline Diff 块、Visual Option Card 全部采用 `Shape::Concentric` + `corner_radius(CARD_RADIUS)`，与 macOS 窗口外框曲率形成天然同心弧。
   - **删除**代码中散落的 `8pt`、`10pt`、`12pt` 非标卡片圆角（`overlays.rs:385`、`navigation.rs:388,584,648`）。
2. **所有交互控件与徽标统一 `Shape::Capsule`**：
   - `action_button`、`icon_action`、`segmented_pill`、`inline_stepper`、`frameless_search`、`frameless_input`、`select_menu`、`pill_chip`、附件芯片、浮空操作胶囊、侧栏行高亮全部使用胶囊形。
   - 唯一例外：20×20 Settings 图标底块与 6px 快捷键键帽保留 `BADGE_RADIUS = 6`。
3. **零裸 `octara_kit` 样式泄漏**：
   - 将 `approval.rs` 中的裸 `octara_kit::button`、`settings/pages/tools.rs` 的 `shortcut_recorder` 按钮、`settings/mod.rs` 的 `edit_text` 输入框与 `choice_menu` 下拉，全部纳入 `design/controls` 无边框胶囊控件体系。

---

### Law 4：三阶中性字色与克制语义色

- **三阶中性文字**（占界面 90% 以上面积）：
  - **Primary**（`ColorToken::Label`）：Light `#161618` / Dark `#F2F2F4`（与 L1 对比度 ≥ 13:1）
  - **Secondary**（`ColorToken::LabelSecondary`）：Light `#6C6C72` / Dark `#98989F`（对比度 ≥ 4.5:1）
  - **Tertiary**（`ColorToken::LabelTertiary`）：Light `#96969C` / Dark `#686870`（时间、辅助提示、静默元数据）
- **语义色仅允许出现在 4 类信号位**：
  1. 主按钮 / 当前焦点高亮（`Accent`）；
  2. 全库唯一的 `status_dot`（`6px` 圆点：`Working` Accent / `Blocked` Warning / `Error` Danger / `Done` Success）；
  3. 低饱和度 Diff 行背景（新增 `Success @ 6.5%`、删除 `Danger @ 7.5%`）；
  4. 危险操作与安全审批警示（`Danger`）。
- 所有数字指标（Token 占比、Diff `+/-` 行数、运行时间、6 位 SAS 配对码）统一启用 `StyleProp::TabularNums(true)`。

---

### Law 5：静默常态与悬停浮现（Calm Resting, Hover-Reveal）

- **Pane Header 静默化**：常态仅显示柔和图标与标题，右侧 5 按钮操作组（Split Right / Split Down / Zoom / Detach / Close）默认 `opacity(0.0)`，仅在面板 `:hover` 或 `State::FOCUS_WITHIN` 时以 140ms 淡入。
- **侧栏静默化**：工作区组头常态不显示 `+` 按钮，悬停或聚焦时淡入；子进程树使用 `hairline()` 细引导线与 focus-live 折叠。
- **流内容静默化**：无多余 `>` / `>_` 前缀图标，思考/工具折叠块采用极简 `quiet_disclosure` + `hairline()` 竖向引导线，用户消息右对齐形成对话节奏。
- **无障碍硬约束**：任何 hover-reveal 元素都必须支持 `State::FOCUS_WITHIN` 显露，保证纯键盘导航与 VoiceOver 完全可达。

---

## 2. 浮层收敛与 Peek 居中模态化

### 2.1 三原语替代七套实现

所有浮层统一收口为 `design/surface.rs` 提供的 **3 个正交原语**：

| 原语 | 替代现状中的哪些实现 | 视觉与交互规格 |
| --- | --- | --- |
| **`CenteredModal`** | Command Palette 裸 modal、Peek `edge_sheet`、`approval.rs` `OverlayExt::sheet`、Pairing 弹窗 | `LayerPolicy::modal` + 柔和 Scrim（Light `black@14%`, Dark `black@36%`）+ 居中 `L2 Floating`（`16pt` 圆角、`GlassThick` + `Z2`）+ 统一 `16pt` 头部；`Esc` 或点击 Scrim 关闭（Security 模式禁点 Scrim） |
| **`AnchoredPopover`** | 3 处重复 `PopoverState::controlled`（`activity.rs`、`layout.rs`、`picker.rs`）、`model_menu.rs`、`settings::choice_menu` | 唯一封装 `PopoverState::controlled` + `FocusTrapFeatures` + `floating_surface(Thick)` + 键盘上下导航 |
| **`FloatingPill`** | 裸 `.absolute()` 胶囊（`Jump to latest`、`Cite \| Copy`、Notice Toast） | `Shape::Capsule` + `Material::GlassChrome` + `Z2`，统一边距与淡入动效 |

### 2.2 Peek 从右侧切边抽屉升级为 Centered Modal

**为什么切换？**
1. 现有 `edge_sheet` 贴靠窗口右侧切出，与外窗口 `16pt` 圆角和底层 L1 面板 `16pt` 圆角叠在一起，造成“方角套圆角”的三重边界杂乱；
2. 居中模态让 **Command Palette / Peek / Approval / Pairing** 全部共享同一种“瞬时聚焦”心智模型，显著减少视觉概念与代码分支。

**Centered Peek 精确规格**：
- **桌面尺寸**：`width = min(820px, 84% window)`、`height = min(680px, 82% window)`，视觉居中，留出四周微暗 Scrim 聚焦阅读。
- **统一头部（`16pt` 左右对齐）**：左侧 `block_icon` + 标题 + 次级路径/来源；右侧仅保留 2 个胶囊动作 —— **`Pin in split`（`⌘↩`）**（将 Peek 转为对等 L1 分屏卡片，立即关闭模态）与 **`×`（`Esc`）**。
- **支持全部 Peek 目标**：文件/Artifact 阅读、Diff 审阅、Agent 进程速览、Browser 证据预览、Memory / Schedule 工具面板全部复用同一 `CenteredModal` 容器与 `peek_header`（彻底消灭 3 份重复的 Peek Header）。
- **移动端自适应（iOS 兼容）**：在紧凑宽度（compact viewport）下，`CenteredModal` 自动切换为底部升起圆角卡片（顶部 16pt 圆角 + 安全区 bottom inset），调用方零分支。
- **捕获与安全不变量零回归**：Peek 仍挂载在 `LayerPolicy::modal` 顶层模态层（位于 `tree.modal_layers()` 内），继续保留 `test_id("peek-content")` 与 `test_id("host-security-surface")`，确保 `capture_pane` 隔离围栏、所有 Peek 键盘测试和审批测试 100% 通过。

---

## 3. 目标模块架构与文件精简蓝图

### 3.1 核心工程原则：生产与 Gallery 同源（Single Source of Truth）

重构后，`design/` 中**不再存在任何仅服务 Gallery 的平行组件**。`design/gallery.rs` 只做 fixture 数据注入与页面编排，直接渲染生产级组件。这不仅削减 ~2,000+ 行重复代码，也彻底消灭“Gallery 好看但生产漂移”的历史顽疾。

### 3.2 模块重构前后对比（50 文件 → 28 文件）

#### A. `design/`：12 文件 (6,540L) → 6 文件（保留外部兼容导出）

| 重构后文件 | 合并来源 / 职责 | 消除的冗余 |
| --- | --- | --- |
| `design/theme.rs` | 合并原 `tokens.rs` (107L) + `theme.rs` (455L) | 统一 L0/L1/L2 光学令牌、`8pt/16pt` 空间令牌、`CARD_RADIUS=16`；删除 `SETTINGS_*` 反极性色板；修复 `window_backdrop` `StyleCondition` 响应 bug |
| `design/appearance.rs` | 精简原 `appearance.rs` (430L) | 保持 `ClientAppearancePrefs`、`ImportedTheme`、`TerminalAppearanceKey` 等外部契约；移除 0 调用的 `preview_palette` 与无效开关 `extended_theme_palette` |
| `design/controls.rs` | 合并原 `icons.rs` (124L) + `controls.rs` (653L) | 合并 `segmented_pill` + `segmented_pill_custom` + `picker::chips` 为唯一实现；新增 `pill_chip`、`frameless_input`、`select_menu`、`status_dot`、`Keyed<T>`；统一 `badge` 消除 `navigation.rs` 内联副本 |
| `design/surface.rs` | 合并原 `surfaces.rs` (622L) + `overlays.rs` (640L) 有效部分 | 提供双层 L1 `pane_card`/`grouped_card`/`grouped_row`、L2 `floating_surface`、`CenteredModal`、`AnchoredPopover`、`FloatingPill`、`gap_handle`；**删除** gallery-only `command_palette_view`、`device_setup_card`、`pairing_fixture`、`pane_frame`、`hover_gap_handle` |
| `design/navigation.rs` | 精简原 `navigation.rs` (802L) | `DaemonStatus` 补齐 `Unavailable`（消灭 `settings/mod.rs` 手写 fallback）；删除死函数 `card_deck_icon`；统一卡片圆角与内边距 |
| `design/stream.rs` | 整合原 `stream.rs` (1,108L) + `composer.rs` (546L) 共享原语 | 唯一 `markdown_config`、唯一 `diff_view`（消灭 3 份重复 Diff）、唯一 `composer_shell` + `attachment_chip`；**删除** gallery-only `floating_composer` 与 `security_surface_card` |
| `design/gallery.rs` | 精简原 `gallery.rs` (1,039L) | 仅保留屏目枚举、fixture 数据与生产组件装配；仍作为 `octoii-ui` 二进制/Gallery 入口 |

> 注：为保证 `crates/octoii-ui` 内部及 `apps/octoii-desktop` 现有 `design::{appearance, controls, theme, gallery}` 路径平滑过渡，`design/mod.rs` 精简保留必要模块重导出（`design/` 实际 `.rs` 文件为 7+1 `mod.rs` = 8 文件，较原 12 文件减少 4 个，LOC 预计从 6,540 降至 ~3,900）。

#### B. `surface/`：10 文件 (4,656L) → 6 文件

| 重构后文件 | 合并 / 拆分来源 | 架构收益 |
| --- | --- | --- |
| `surface/mod.rs` | 合并原 `mod.rs` (44L) + `vt.rs` (24L) + `scene.rs` (77L) | 消灭 3 个极小文件，删除死函数 `packet_view`，提供统一 `block_icon(BlockKind)`（消除 `Diff` 图标漂移） |
| `surface/stream.rs` | 从 `doc.rs` (2,677L) 拆出 | 专注 Agent 消息流渲染、滚动锚定与 `FloatingPill`（`Jump to latest`、`Cite \| Copy`） |
| `surface/composer.rs` | 从 `doc.rs` 拆出 + 合并 `attachments.rs` (250L) + `model_menu.rs` (301L) | 唯一的生产 Composer 状态机、附件托盘、模型/模式 `AnchoredPopover`、`@`/`/` 补全菜单，彻底消灭与 `design/composer.rs` 的样式重复 |
| `surface/document.rs` | 从 `doc.rs` 拆出 | 专注 Mounted `DocBlock`（Diff / File / Artifact / Changes / Checks），复用 `design/stream::diff_view` 并严格保持单 `RichSpan` 节点 UTF-8 字节对齐 |
| `surface/browser.rs` | 保留原 `browser.rs` (453L) | 专注内嵌原生浏览器承载与证据引用按钮（保持在 `document-pane` 之外） |
| `surface/directives.rs` | 合并原 `directives/{mod,choice,tests}.rs`（或保留 `directives/` 2 文件） | 保持指令槽渲染、选择回执与静态 Scene 隔离 |

#### C. `chrome/` + `picker.rs` + `approval.rs`：11 文件 (9,413L) → 7 文件

| 重构后文件 | 变更说明 |
| --- | --- |
| `chrome/mod.rs` | 抽取 `WindowMount::with_window`（消除 ~25 处窗口查找样板）；对外全部 `pub` 函数与类型签名 100% 兼容 |
| `chrome/layout.rs` | 删除 L858 多余 `.clipped()`；Peek 切换至 `CenteredModal`；抽取唯一 `peek_header`（消除 3 处重复）；工具栏菜单接入 `AnchoredPopover`（修复 Light 硬编码）；合并 `chrome/activity.rs` 的 popover 挂载 |
| `chrome/activity.rs` | 精简聚焦活动数据聚合与通知门控，视图复用 `AnchoredPopover` + 统一 `status_dot` |
| `chrome/browser.rs` | 合并原 `chrome/evidence.rs` (109L)，统一浏览器会话与证据跳转 |
| `chrome/tools.rs` | 合并原 `chrome/tools/{mod,memory,schedule}.rs` (1,299L)，统一复用 `design/controls`、`design/surface` 与 `peek_header` |
| `picker.rs` | Command Palette 迁入 `CenteredModal`；侧栏 `All \| Active \| Blocked` 复用 `design/controls::segmented_pill`（删除手写 `chips`）；状态点与搜索复用共享原语 |
| `approval.rs` | 迁入 `CenteredModal` + 设计系统按钮；吸收原 `settings/pairing.rs` (138L，通过 `settings::PairingCard` 保持重导出兼容)；导出 `escape_untrusted_text` 供 `octoii-desktop` 复用（消除重复转义代码） |
| `chrome/tests.rs` | 保留全量行为与安全回归测试（计入测试文件） |

#### D. `settings/`：9 文件 (3,408L) → 4 文件（+ `tests.rs`）

| 重构后文件 | 变更说明 |
| --- | --- |
| `settings/mod.rs` | 合并原 `search.rs` (136L，复用统一查询匹配器)；取消两级路由与 `unreachable!()`；窗口全面切换至统一 L0/L1/L2 色板与 `TOOLBAR_HEIGHT`；删除手写 `DaemonState::Unavailable` 卡片、`tint()`、`segments()`、`choice_menu` 重复实现 |
| `settings/model.rs` | 精简清理未接线的远期占位字段（待 §6 确认） |
| `settings/appearance.rs` | 清理未用 `_style` projection、清理死开关 `extended_theme_palette`；卡片行统一 `16pt` 内边距 |
| `settings/pages.rs` | 合并原 `pages/{mod,hosts,tools}.rs` (1,380L)，消除 3 处子行 padding、3 处 pill chip、2 处竖线、裸 `octara_kit` 按钮/输入框以及重复的 `ACTIONS` 兜底构造 |
| `settings/tests.rs` | 保留并新增 Settings 光学一致性 & 无障碍测试 |

#### E. `model/` + `directives.rs`：7 文件 (4,301L) → 6 文件

- 抽取全库唯一的 `model::search::matches_query`（替代 4 处重复子序列/分词过滤）；
- 清理仅测试使用的死 API（`PaneScrollState`、`ChromeMode::left_button`、`SplitTree::layout_spec`、`RadarCounts`、`radar_notifications`、`SelectionExtent`）与未消费 `HostEffect` 变体；
- 消除 `ChromeMode` 与 `ToolbarLayout` 双份状态重复对账；
- `directives.rs` 保持不变。

#### F. 汇总瘦身预期

| 指标 | 重构前 | 重构后（目标） | 变化 |
| --- | ---: | ---: | ---: |
| `.rs` 文件数 | 50 | ~28–30 | **-40% ~ -44%** |
| 重复 UI 实现（Palette / Composer / Pill / Diff / Peek Header / Status Dot） | 17 处 | 0 处（全部单一事实源） | **-100%** |
| 浮层挂载原语种类 | 7 套 | 3 套（`CenteredModal` / `AnchoredPopover` / `FloatingPill`） | **-57%** |
| 总代码量（含测试） | 29,165 LOC | ~20,500–22,000 LOC | **-25% ~ -30%** |

---

### 3.3 Crate 外部边界兼容契约（零破坏保证）

以下所有外部消费者依赖的公开 API 在重构前后**保持完整兼容**：

- **`apps/octoii-desktop`**：
  - 根导出：`WindowMount`、`app`、`desktop_app`
  - `chrome::*`：全部 30+ 公开状态更新/查询函数与类型（`Intent`、`ToolCall`、`BrowserAction`、`BrowserPresentation`、`ConfiguredPicker*`、`ConfiguredShortcut` 等）
  - `approval::*`：`HostSecuritySurface`、`security_sheet`、`mount_security_surface`、`begin_security_surface`、`dismiss_security_surface`、`security_active`、`security_surface_matches`
  - `settings::*`：`mount_settings`、`SettingsState`、`SettingsPage`、`SettingsSnapshot`、`SettingsAction`、`PairingCard`（从 `approval` 重导出）、各页面结构体
  - `design::{appearance, controls, theme, gallery}`：`ClientAppearancePrefs`、`ImportedTheme`、`ToolbarLayout`、`ColorSchemePref`、`PaneMaterial`、`TerminalAppearanceKey`、`TerminalCursorPref`、`TerminalPalette`、`ActionTone`、`action_button`、`gallery::{Screen, startup}`
  - `model::*`：`Action`、`ACTIONS`、`BindingSource`、`NewPaneKind`、`RunMode`、`WorkspacePrefs`
  - *顺带精简 `apps/octoii-desktop`*：统一 Settings 窗口 `traffic_light_offset: Some(Point::new(16., 14.))`（`macos/settings.rs:206`、`visual_demo/settings.rs:46`）；`macos/settings.rs:849` 复用 `octoii_ui::approval::escape_untrusted_text`；安全/配对弹窗内容移除裸 `octara_kit` 样式混用。
- **`apps/octoii-cli`**：`directives::*` 与 `model::{Action, Catalog, PeekTarget}` 零变动。
- **`crates/octoii-daemon`**：`WindowMount`、`app`、`chrome::update`、`approval::{ApprovalMount, ApprovalPresentation}` 零变动。

---

## 4. 不可破坏的系统不变量（Hard Invariants）

重构的每一个阶段提交前，以下 8 项必须全部成立：

1. **分屏子树挂载稳定性**：`CanvasKey::eq` 必须继续忽略 `SplitTree::Split.ratio`，拖拽分割线、缩放、切焦点、切换工具栏边缘绝不能卸载活 Terminal / Browser / Agent 子树。
2. **截图与捕获围栏（`PaintedCapture` / `capture_pane`）**：
   - `BlockKind::Browser` 始终返回 `CaptureUnavailable`；
   - `tree.modal_layers()` 必须包含 `"host-security-surface"` 与 `"peek-content"`；
   - 保留 test ID：`"capture-block-{id}"`、`"document-pane-{id}"`、`"document-region-{id}"`、`"document-text-{id}"`；
   - `"browser-evidence-open"` 必须继续位于 `"document-pane"` 之外。
3. **选区引用字节对齐（`AnchoredDraft`）**：Diff / File / Artifact 面板必须保持单文本节点（`RichSpan`）UTF-8 字节偏移精确对齐；仅已提交消息可生成 `"entry-message-source-..."` 引用锚点。
4. **安全表面铁律**：
   - 所有 `.sensitive()` 标注不变（含 QR 码与 6 位 SAS）；
   - 受保护操作继续吞掉裸 `Space` / `Enter`，只响应显式点击或 `⌘↩`；
   - `script_ticket` 保持 bidi / 控制字符转义；`shell.security` 锁闭门禁不变；
   - `scene` 指令保持纯静态无交互；指令上限 `MAX_DIRECTIVES = 8`、`MAX_BYTES = 16KB`。
5. **跨端零 OS 依赖边界**：`cargo check --target aarch64-apple-ios -p octoii-ui` 与 `python3 tools/check_layers.py --slice3-exit` 全绿。
6. **无障碍零告警**：所有 `HeadlessDriver` 的 `AgentCommand::Audit` 0 findings；所有 hover-reveal 控件支持 `State::FOCUS_WITHIN`。
7. **2× 高清视觉验证**：核心界面变更必须提供 macOS 实机 Light + Dark 双主题截图复核，验证光学层次与像素对齐。
8. **命名纯净性**：生产代码、`docs/UI_DESIGN.md`、测试零外部产品名。

---

## 5. 分阶段实施路线图与验收门禁

为控制风险、保证每个阶段都可编译、可测试、可视觉验收，重构分为 4 个独立交付阶段：

### Phase R1：光学底座、空间栅格与色板大一统（视觉质变第一步）
- **改动**：
  - 修复 `window_backdrop` 的 `StyleCondition::Light`/`Dark` 响应 bug，落地 Law 1 光学公式（Light 1px 细描边 + 双层柔和阴影；Dark 曜石底 + 细微高光缘）；
  - 实现 `CardOuter`（外阴影无裁切）+ `CardInner`（圆角裁切）双层结构，删除 `chrome/layout.rs:858` 冗余 `.clipped()`；
  - 落地 Law 2 & Law 3：`PANE_GAP = 8pt`、所有 Pane Header / Content 统一 `16pt` 左对齐轴、`CARD_RADIUS = 16pt`、`Capsule` 控件；
  - 废除 `SETTINGS_*` 反转色板，Settings 窗口切换为统一 L0/L1/L2 与 `TOOLBAR_HEIGHT` + `traffic_light_offset`；
  - 删除 `floating_panel` 的 `theme: DesignTheme` 参数，彻底修复 3 处 `ColorScheme::Light` 硬编码 bug。
- **验收门禁**：`cargo test -p octoii-ui` + `clippy -D warnings` + 实机 macOS Light/Dark 主窗口 & Settings 窗口对比截图（确认 Light 卡片边缘/阴影呼吸感 + Settings 嵌套控件清晰对比度 + 16pt 头身对齐）。

### Phase R2：三原语浮层收敛与 Peek 居中模态化
- **改动**：
  - 在 `design/surface.rs` 落地 `CenteredModal`、`AnchoredPopover`、`FloatingPill`；
  - Peek 从 `edge_sheet` 切换为 `CenteredModal`（`min(820,84%) × min(680,82%)`，统一 `peek_header` + `Pin in split` + 移动端底部自适应，保持 `peek-content` modal fence）；
  - `picker.rs`（Command Palette）与 `approval.rs`（`HostSecuritySurface` + 吸收 `settings/pairing.rs`）迁入 `CenteredModal` 并替换所有裸 `octara_kit` 按钮/输入框；
  - 3 处 `PopoverState::controlled`、`model_menu.rs`、`settings::choice_menu` 统一迁入 `AnchoredPopover`；
  - 删除 `design/overlays.rs` 中全部 gallery-only 重复视图。
- **验收门禁**：全量 `octoii-ui` + `octoii-daemon` (`approval_golden`) + `octoii-desktop` (`capture_pane`) 测试全绿 + 实机 Light/Dark Peek 居中模态 / Command Palette / Approval 截图验收。

### Phase R3：`design/`、`surface/doc.rs`、`chrome/` 深度去重与模块瘦身
- **改动**：
  - 合并 `design/` 碎片文件（`tokens`+`theme`、`icons`+`controls`、`surfaces`+`overlays`、`stream`+`composer`），删除所有 gallery-only 平行副本，`gallery.rs` 改为直接装配生产组件；
  - 拆解 2,677L `surface/doc.rs` → `surface/{stream,composer,document}.rs`，合并 `surface/{vt,scene}` 至 `surface/mod.rs`；
  - 合并 `segmented_pill`×3、Diff×3、状态点×4、`BlockKind` 图标×2、dummy `Display`×13、`WindowMount` 查找×25、`chrome/evidence.rs`、`chrome/tools/*`。
- **验收门禁**：workspace 测试 + `clippy -D warnings` + `check_layers.py --slice3-exit` + `aarch64-apple-ios` 编译 + Gallery 全屏无障碍与快照验证。

### Phase R4：`settings/` 与 `model/` 清理 + `docs/UI_DESIGN.md` 同步
- **改动**：
  - 合并 `settings/`（`search` 入 `mod`，`pages/{mod,hosts,tools}` 整合，消除 `DaemonState::Unavailable` 手写 fallback、重复 padding/chip/divider 与裸 `octara_kit` 控件）；
  - 统一 4 处搜索匹配器到 `model::search`；清理 `model/` 死代码与 `ChromeMode`/`ToolbarLayout` 双状态；按确认方案清理 `settings/model.rs` 未接线占位能力；
  - 更新 `docs/UI_DESIGN.md` 与 `RFC-0010` 状态，完整记录最终设计公理与模块图谱。
- **验收门禁**：全 workspace 测试（`octoii-ui` / `octoii-desktop` / `octoii-daemon` / `octoii-cli`）+ `clippy -D warnings` + `check_layers.py --slice3-exit` + `aarch64-apple-ios` + 最终实机 Light/Dark 全场景回归截图。

---

## 6. 已确认决策项（Signed-off Decisions）

以下决策均已确认，作为 Phase R1–R4 执行依据：

1. **并行推进策略（Octoii × Octara）**：
   - **Octara 侧**：不引入嵌入渲染树的 `NSButton`/`NSSwitch` 等重型 Platform View，而是以 [0010-octara-upstream-requirements.md](./0010-octara-upstream-requirements.md) 推进 4 项精准原生底层能力（SF Symbols + Stroke 细线集、窗口级 `Theme::scheme` + macOS 26 Liquid Glass、原生 `NSMenu`、`octara-kit` 光学默认控件）。
   - **Octoii 侧**：立即按 Phase R1 → R2 → R3 → R4 推进全量重构；图标先升级为跨端 `PathStyle::Stroke` 细线矢量（待 Octara 上游发布 SF Symbols 后无缝切换），不互相阻塞。
2. **清理未接线 Settings 能力**：`settings/model.rs` 中 8 个未接线的远期能力项及未生效的 `extended_theme_palette` 在 Phase R4 清理，界面不保留永久置灰假开关。
3. **吸收现有工作树 Light 调试改动**：`design/theme.rs` 与 `design/surfaces.rs` 中未提交的临时 Light 试验代码在 Phase R1 中直接由规范的 `WINDOW_BACKDROP_GLASS` + 双层卡片结构替代。
4. **交付与验证节奏**：按 Phase R1 → R2 → R3 → R4 逐步推进，在 R1 / R2 / R4 提供 macOS Light/Dark 实机截图像素级复核。
