# Octoii — Octara `0.0.5 → 0.0.7` 一步升级与架构瘦身规格书

> **状态**：用户已确认方案，交由实施线程分 3 个 Wave 落地
> **基线提交**：`ui` 分支 `c8a83e7`（工作区干净，219 项测试全绿）
> **目标基座**：`octara` / `octara-kit` / `octara-icons` / `octara-host-native` / `octara-inspect` / `octara-markdown`（`features = ["highlight", "math", "media", "composer"]`）全部升级至 **`"0.0.7"`**（已全部发布至 crates.io；本地只读源码参考 `/Users/devxiyang/code/octoii-works/octara` @ tag `0.0.7` / `ce86005`）
> **硬性约束**：严格遵循 `AGENTS.md`（零向后兼容、零布尔标志参数、Clean Code、KISS/YAGNI、内联 `#[cfg(test)] mod tests`，不 push 至远端）。

---

## 0. 核心目标与用户已确认决议

1. **吃透 `Octara 0.0.6 + 0.0.7` 全部底座红利**：
   - `0.0.6`：真细粒度 `#[derive(Store)]`、统一 `Readable`/`Writable`、`RowSignal: Copy`、`cx.memo_with` / `w.mutate` / `Trigger`、4 微管线 GPU（`draw_calls <= 4`）、2D Grid 命中、稳态帧 0 堆分配、`octara audit`。
   - `0.0.7`：M1 双父链（Portal/Overlay 自动继承主题）、M2 响应式 `WindowPresentation { title, theme, material }` + Dock Badge / 注意力提示、M3 多模态剪贴板 `on_paste` + `ClipboardItem` + `Ask::pick_directory`、M4 `LinkEvent.modifiers` + `TextStreamSink` FIFO `try_clear`/`try_replace` + 窗口共享 `WindowTooltipLayer`、M5 Layer-0 `InlineContent::Pill`（Parley 真实测宽 + 图标合入胶囊）+ `#L10-L20` + 富 `Completion` + 响应式 `streaming_effects_with` + `__eh_frame` 瘦身。
2. **大做减法（预计净删 ~500 行 `0.0.5` 期间的绕过代码）**：
   - 彻底删除 `design/modal.rs`、`design::theme_portal`、9 处浮层补丁包装及 `design/popups.rs` 的重复封装；
   - 彻底删除 `thread/live.rs` 中 `expected: Cell<usize>` 字节计数与 17ms 轮询 `drain()`；
   - 复测移除根 `Cargo.toml` 中 `[profile.test.package.octoii-ui] opt-level = 1`（若 `opt-level = 0` 下 macOS 链接完全干净无 `__eh_frame` 告警则删除，否则保留）。
3. **恢复原汁原味的 macOS 毛玻璃侧栏（用户明确确认）**：
   - 借助 `0.0.7` 的响应式 `WindowPresentation`，`tree.theme`、GPU 清屏色与 macOS `NSWindow.appearance` / `NSVisualEffectView` 全链路同步更新，不再存在“暗色侧栏透出白底/浅毛玻璃变成 `#707070` 灰底”的问题；
   - 恢复 `WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)`（设置页切 `opaque_windows` 实时热切换材质，无需重启窗口！）与侧栏 `SIDEBAR.alpha(0.84)`（在 `!compact && !opaque_windows` 时启用；`compact || opaque_windows` 时使用不透明 `SIDEBAR`）。
4. **保持视觉不变量**：`DetailsFloat` 浮动卡片形态、默认主题名 **`Default`**、Markdown 正文 **`13–14px`** 且 **`H1 ≤ 14.5px`**、无边框编辑流、纯图标代码复制按钮、克制行内代码底色。

---

## 1. Wave 1 — 升级 `0.0.7`、迁移 Signals/`Store`、上线 `WindowPresentation` 并清零绕过代码

### 1.1 依赖升级与编译体积复测
- `Cargo.toml`：全部 6 个 `octara*` 依赖从 `"0.0.5"` 升级为 `"0.0.7"`。
- `AGENTS.md`：更新 Octara 版本号说明为 `0.0.7`（`octara-markdown 0.0.7`）。
- 实测删掉 `[profile.test.package.octoii-ui] opt-level = 1` 后跑 `cargo test -p octoii-desktop --no-run`：若无 `__eh_frame` 链接错误/告警则彻底移除，否则保留。

### 1.2 统一 `Readable`/`Writable`、`RowSignal: Copy` 与剪贴板请求升级
- `Binding<T>` 全部迁为上下文驱动：`r.get(b)`、`r.with(b, f)`、`b.sample(binding)`、`w.set(b, v)`、`w.mutate(b, f)`。
- `RowSignal<T>` 升级为 `Copy`（可能缺失行使用 `r.try_get(row)` / `r.try_with(row, f)`），清理 `sidebar/list`、`thread/work`、`views/terminal`、`panel/mod`、`design/code`、`settings/sections` 等处冗余的 `.clone()`。
- 剪贴板读取（如 `settings/appearance.rs` 主题导入）：
  - `ServiceRequest::ReadClipboardText` → `ServiceRequest::ReadClipboard { accept: ClipboardKinds::TEXT }`
  - `ServiceOutcome::ClipboardText(text)` → `outcome.clipboard_text()`（匹配 `ServiceOutcome::Clipboard(_)`）。

### 1.3 真细粒度 `#[derive(Store)]` + `memo_with` / `mutate`
- **`crates/octoii-ui/src/theme.rs` & `shell/state.rs`**：
  - 将 `ThemeSettings`（及嵌套 `CodexThemeSpec` / `ThemePalette` 按需标注 `#[store(nested)]`）接入 `#[derive(Store)]`，`AppearanceState.theme` 改为 `Store<ThemeSettings>`（创建用 `b.store(theme)`）。
  - 精确依赖拆分：
    - `App::reading_width` 只读 `app.appearance.theme.full_width_pages()` → 切换全宽阅读 **0 次唤醒** `active_theme` 与 `prose_theme`；
    - `prose::theme_memo` 只读 `theme.content_font_size()` 与 `theme.code_font_size()` → 调正文字号/代码字号 **0 次唤醒** `active_theme`；
    - `reduce_motion` 只读 `preferences` 与 `theme.reduce_motion()`；
    - `active_theme` 只读 `system`、`theme.appearance()`、`theme.ui_font_size()` 与对应 `theme.light()`/`theme.dark()`。
  - 保存外观 `b.watch` 继续监听聚合 `r.get(app.appearance.theme)` 落盘。
- **热路径 `memo_with` & `mutate`**：
  - `sidebar/list.rs`（筛选排序线程表）、`composer/attachments.rs`（补全候选）与 `details.rs`（花费聚合）按需采用 `b.memo_with` 原地复用缓冲；
  - `panel/state.rs`、`composer` 草稿/引用/附件与 `workspace_info` 的条件写入改用 `w.mutate(..., |v| -> bool)` 精确标脏。

### 1.4 响应式 `WindowPresentation` + 恢复原汁原味毛玻璃侧栏 + 删除 460+ 行 Portal 绕过
1. **窗口级响应式绑定（`crates/octoii-ui/src/shell/mod.rs` & `lib.rs`）**：
   - 在 `shell::root` 中直接绑定 `b.bind_window_presentation(...)`（或分别调用 `b.bind_window_theme`、`b.bind_window_material`、`b.bind_window_title`）：
     - **`theme`**：`r.get(app.appearance.active_theme)` —— 一步同步 `tree.theme`、GPU 清屏色、Overlay root、Overlay Scrollbar 与 macOS `NSWindow.appearance`。
     - **`material`**：
       ```rust
       let system = r.get(app.appearance.system);
       let opaque = match r.get(app.appearance.theme.appearance()).variant(system) {
           ThemeVariant::Light => r.with(app.appearance.theme.light(), |s| s.palette.opaque_windows),
           ThemeVariant::Dark => r.with(app.appearance.theme.dark(), |s| s.palette.opaque_windows),
       };
       if opaque {
           WindowMaterial::Opaque
       } else {
           WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
       }
       ```
       —— 设置页切换 “Opaque windows” **立刻在当前已打开窗口生效**，不再需要重启窗口！
     - **`title`**：选中线程时为 `"<线程标题> — Octoii"`（从 `summaries` / `meta` 读取），其余页面（New thread / Triage / Automations / Integrations）为 `"Octoii"`。
   - **删除**根 `col()` 上的 `.theme_patch(patch)` 与 `b.provide(patch)`！
2. **恢复原汁原味的毛玻璃侧栏**：
   - `crates/octoii-ui/src/shell/mod.rs`：
     - `vibrant` 变为响应式 `Memo<bool>`（`r.get(material) != WindowMaterial::Opaque`）；
     - 根 `col()` 在 `vibrant` 时不铺不透明背景（让侧栏区域透出原生 `NSVisualEffectView` 毛玻璃；在 headless 非透明表面下，Octara `0.0.7` 已用同步后的当前 `WindowPresentation.theme` 清屏，Dark 为 `#181818`，绝不会再透出白色！），`!vibrant` 时 `.bg(ColorToken::Background)`；
     - 主体 `body`、`splitter` 与 `panel` 始终 `.bg(ColorToken::Surface)`，确保主内容区清爽不杂乱。
   - `crates/octoii-ui/src/sidebar/mod.rs`：
     - 恢复响应式侧栏背景：当 `vibrant && !r.get(app.layout.compact)` 时返回 `SIDEBAR.alpha(0.84)`（macOS 呈现原生半透明毛玻璃，headless Dark 混合在 `#181818` 之上呈现深炭黑 `#141414`、Light 混合在 `#ffffff` 之上呈现 `#f8f8f8`）；否则返回不透明 `SIDEBAR`。
3. **彻底清除 Portal 主题绕过层**：
   - 删除 `crates/octoii-ui/src/design/modal.rs`（相关弹窗直接采用 `octara_kit::dialog` 或极简无补丁 `DialogState`）。
   - 删除 `crates/octoii-ui/src/design/mod.rs` 中的 `theme_portal` 函数，并清理全部 9 处调用（`composer/controls.rs`、`design/modal.rs`、`design/popups.rs`、`settings/mod.rs`、`shell/mod.rs`、`sidebar/footer.rs`、`sidebar/list/row.rs`）。
   - 大幅瘦身 `crates/octoii-ui/src/design/popups.rs`：直接复用原生 `octara_kit::{popover, combobox}`，仅保留极薄的 Raycast 风格样式辅助函数。

### 1.5 彻底简化 `ThreadLiveHub` 无锁流交接（`crates/octoii-ui/src/thread/live.rs`）
- 利用 `Octara 0.0.7` 的 `TextStreamSink::{try_send, try_clear, try_replace}`（128B 对齐 SPSC 环内置严格 FIFO `TextStreamOp`）和 `WriteCx::drain_text_stream(buffer)`：
  - **彻底删除** `TextIngress.expected: Rc<Cell<usize>>`、清空监听 `b.watch` 以及 `LiveIngress::drain()` 的 17ms 轮询 `sleep` 循环！
  - `seed` / `running_llm` 重置直接调用 `sink.try_replace(text)` / `sink.try_clear()`（若环满则返回 `Err(TextStreamError::Full(op))`，此时单次 `task.write(|w| { w.drain_text_stream(buffer); apply_op(w, buffer, op); })` 同步排空后写入，零竞态、零轮询、零丢字！）；
  - 持久 `AssistantTurn` / `TurnCancelled` / `TurnFailed` 覆盖当前代次时，直接 `w.drain_text_stream(buffer)` + 清空缓冲并设 `finished = true`，零闪烁交接。

---

## 2. Wave 2 — 全面接入 `0.0.7` 新交互与多模态能力

### 2.1 Composer `⌘V` 多模态剪贴板粘贴（图片 & 文件）
- **涉及文件**：`crates/octoii-ui/src/composer/{mod,attachments}.rs`
- 在 Composer 编辑器（或 `compose_box` 外壳，利用 `on_paste` 沿 `logical_parent` 冒泡特性）挂载 `.on_paste(move |w, event: &PasteEvent| -> bool)`：
  - 遍历 `event.items`：
    - 若包含 `ClipboardItem::Image { media_type, bytes }`：
      - 校验 `bytes.len() <= ATTACHMENT_LIMIT`（超限用 `app.report(...)` 友好提示）；
      - 按 `media_type` 推导扩展名与文件名（如 `image/png` → `"pasted-image.png"`、`image/jpeg` → `"pasted-image.jpg"`、`image/webp` → `"pasted-image.webp"`）；
      - 构造 `PickedFile { name, media_type, bytes }` 通过现有 `target.attach(w, app, DraftFile::Picked(Arc::new(file)))` 挂载为附件 chip（New Thread 与现有 Thread 均支持！）；
      - 返回 `true` 消费事件，避免编辑器异常插入。
    - 若包含 `ClipboardItem::Files(paths)`：
      - 逐一调用 `target.attach(w, app, DraftFile::Path(path.clone()))` 并返回 `true`。
    - 若仅含 `ClipboardItem::Text(_)`：返回 `false`，交由编辑器默认文本粘贴处理（支持与撤销栈无缝配合）。

### 2.2 原生目录选择器添加 Workspace（`Ask::pick_directory`）
- **涉及文件**：`crates/octoii-ui/src/settings/sections.rs`
- 在工作区路径输入框旁新增 **`Browse…`** 按钮（`test_id("settings-browse-workspace")`，`icons::FOLDER_OPEN`）：
  - 点击调用 `w.ask(Ask::pick_directory(Some("Choose workspace folder".into())), move |w, answer| ...)`；
  - 收到 `Answer::Paths(Some(paths))` 且取到首目录后，将路径填入 `path` signal 并立即触发 `runtime.register_workspace(dir)`（或在确认后注册，**推荐：选中目录直接填充并注册，减少一次多余点击**；用户取消 `None` 静默忽略）。
  - 保留原有文本输入框与 `"Register workspace"` 按钮，兼顾键盘党和自动化测试。

### 2.3 `Cmd/Ctrl + Click` 直开右侧面板 & 响应式 `streaming_effects` & `#L10-L20`
- **涉及文件**：`crates/octoii-ui/src/prose.rs`、`crates/octoii-ui/src/thread/message.rs`
- 更新 `prose.rs` 中的 `.on_link(move |w, event: &LinkEvent| ...)`:
  - 读取 `let open_in_panel = event.modifiers.intersects(Modifiers::META | Modifiers::CTRL);`
  - 当 `open_in_panel` 为 `true`：
    - `CardRef::InlineView(id)` → 直接 `panel::open_view(w, &app, &thread, &id)`（不走 Quick-Peek）；
    - 工作区文件链接（`src/lib.rs:42`、`./Cargo.toml#L10-L20`、`octoii-file://...`）→ 直接 `set_file` + `set_anchor` + `panel::open_tab(w, app, &thread, TabKey::Files)`；
    - `http://` / `https://` → 返回 `false` 交给宿主外部浏览器。
  - 当 `open_in_panel` 为 `false`（普通单击）：保持安静的 Inline Quick-Peek（`PeekTarget::View` / `PeekTarget::File`）。
- **响应式 `streaming_effects_with`**：
  - `MarkdownConfig::chat().streaming_effects_with(move |r| if r.get(app.appearance.reduce_motion) { StreamingEffects::None } else { StreamingEffects::Fade { duration_secs: 0.14 } })`；
  - `thread/message.rs` 调用 `markdown_stream` 时 `StreamingOptions { effects: None, ..Default::default() }`（继承作用域配置，热切 Reduce Motion 立即生效！）。
- **验证 `#L10-L20` 裸路径自动识别**：确保 `recognize_workspace_path` 与 `workspace_file` 对 `0.0.7` `TextRecognizer::file_paths` 传来的 `./Cargo.toml#L10-L20`、`src/lib.rs#L12-L30`、`src/lib.rs#L12-30` 全格式无损解析为 `ViewAnchor::Lines { start, end }`。
- **验证 Layer-0 `InlineContent::Pill`**：确认 `link_pill_content` 返回的 `LinkPillContent { label, icon, tint }` 在 `0.0.7` 自动通过 Parley 实测单胶囊绘制（图标在胶囊内部、左右对称紧贴，无外挂图标或多余空白）。

### 2.4 Raycast 级富 `@` / `/` 光标补全（`MarkdownComposer`）
- **涉及文件**：`crates/octoii-ui/src/composer/attachments.rs`
- 为所有补全项填充 `0.0.7` 新增的 `.icon(...)`、`.description(...)`、`.category(...)`：
  - 活跃线程：`Completion::new(format!("@{title}"), url).icon(icons::MESSAGE_SQUARE).description(workspace_or_status).category("Threads")`
  - 当前线程 Views：`Completion::new(format!("@{title}"), url).icon(view_kind_glyph(view.kind())).description(kind_label).category("Views")`
  - 工作区文件：`Completion::new(format!("@{path}"), url).icon(icons::FILE_CODE).description(parent_dir).category("Files")`
  - 内置 `/` 命令（`/changes`、`/files`、`/new`、`/settings`、`/clear`）：配对应 Lucide 图标 + 简洁说明 + `.category("Commands")`
  - Saved Skills：`.icon(icons::SPARKLES).description("Skill").category("Skills")`
- 如默认行渲染在截图中不够贴近 `model_picker` 的 Raycast 密度/视觉层次，可用 `MarkdownComposer::editor_with_completion_row` 定制单行排布（左侧图标 + 主标题 + 右对齐弱化副标题/分类），并核查暗色模式下弹层背景自动跟随窗口暗色主题（彻底消灭之前的白底弹层）。

### 2.5 macOS 原生菜单栏 + Dock Badge & 温和注意力提示 + 全局 Hover Tooltip 核验
- **涉及文件**：`crates/octoii-ui/src/shell/mod.rs`、`crates/octoii-ui/src/shell/state.rs`
- **原生菜单栏（`b.menus(move |r| ...)`）**：
  - 接入标准 macOS 菜单结构并全部复用现有 `octoii.*` 命令 ID：
    - `File`：`New Thread` (`⌘N`)、`Settings…` (`⌘,`)
    - `View`：`Toggle Sidebar` (`⌘S` / 现有快捷键)、`Toggle Right Panel` (`⌘\`)、`Command Palette` (`⌘K`)
    - `Thread`：`Changes`、`Stop Work` (`⌘.`，仅运行中 enabled)
- **Dock Badge & 注意力提示**：
  - 在 `App::new` 中 `b.watch` `app.data.approvals(r).len()`：
    - 调用 `w.set_app_badge((count > 0).then(|| Arc::from(count.to_string())))`；
    - 当 `previous == Some(0)` 且 `*count > 0`（新出现待用户审批项）时，调用 `w.request_user_attention(UserAttention::Informational)`。
- **全局 Hover Tooltip**：
  - 确认 `WindowDefinition::new` 默认挂载 `WindowTooltipLayer::default()`，使全应用 15+ 处 `.tooltip("...")` 和 `icon_button` 自动获得延迟视觉提示，无需任何逐按钮封装。

---

## 3. Wave 3 — `octara audit` 自动化门禁、新增端到端测试与 11 屏视觉回归

### 3.1 `octara audit` 接入 `apps/octoii-desktop/src/ui_tests.rs`
- 在桌面端集成测试与 `capture_v2_screens` 关键页面状态上执行 `AgentCommand::Audit`（检查 `ClippedText`、`MissingSemantics`、`DeadFocusTarget`）：
  - 对所有 `DeadFocusTarget` 与 `MissingSemantics` 必须达到 **0 违规**（如有发现一并修复对应组件的 `.label(...)` / 焦点状态！）；
  - 审阅 `ClippedText` 报告，区分有意截断（如侧栏单行省略号线程标题）与意外裁切，修复所有意外裁切。

### 3.2 必补专项测试
1. **细粒度 `Store<ThemeSettings>` 测试**（`octoii-ui` 单测）：改 `full_width_pages` 不触发 `active_theme` / `prose_theme` 重算；改 `code_font_size` 不触发 `active_theme` 重算。
2. **实时 `WindowPresentation` 测试**（`octoii-desktop`）：
   - 切换 `settings-opaque-windows` **当场**将 `window.presentation().material` 从 `Vibrancy(Sidebar)` 变为 `Opaque`（无需重启窗口），且重启后保持持久化；
   - 切换线程实时更新 `window.presentation().title`；
   - `set_system_preferences(Dark)` 实时更新 `window.presentation().theme`，且 **`MarkdownComposer` 补全弹层** 呈现暗色表面。
3. **`Cmd/Ctrl + Click` 链接分层测试**：普通单击打开 `thread-inline-peek`，带 `Modifiers::META` 点击直接打开 `right-panel` 对应 View / 文件行。
4. **裸 `#L10-L20` 文件路径识别测试**：`./Cargo.toml#L10-L20` 与 `src/lib.rs#L12-L30` 自动生成带 `ViewAnchor::Lines` 的链接并支持单击 Quick-Peek / `Cmd+Click` 直达右栏。
5. **Composer `PasteEvent` 多模态粘贴测试**：`ClipboardItem::Image` 挂载为附件 chip 且不污染输入框文本；`ClipboardItem::Files` 挂载文件路径；`ClipboardItem::Text` 未被拦截并正常插入文本。
6. **原生目录选择测试**：点击 `settings-browse-workspace` 触发 `Ask::Paths`（`directories: true, files: false`），回传目录路径后成功注册工作区。
7. **Dock Badge 与 `TextStreamSink` FIFO 重置测试**：待审批数变化正确驱动 `set_app_badge`；流式重置使用 `try_clear`/`try_replace` 无 17ms 轮询且零乱序/丢字。

### 3.3 全量验收门禁（全部必须绿灯）
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p octoii-edge --target wasm32-unknown-unknown
cargo check -p octoii-runtime --target aarch64-apple-ios --lib
OCTOII_CAPTURE_DIR=/tmp/octoii-v2-007 cargo test -p octoii-desktop --lib capture_v2_screens -- --ignored --nocapture
```

### 3.4 必检视觉回归项（逐张审阅 `/tmp/octoii-v2-007/*.png`）
1. **Dark 毛玻璃侧栏**（`01` / `02` / `10`）：确认侧栏在 `SIDEBAR.alpha(0.84)` + `WindowPresentation.theme` 下为深邃协调的炭黑色（`~#141414`），绝不再出现 `#707070` 发灰；
2. **内联 `IPC review` 胶囊**（`02` / `06`）：确认图标合入圆角胶囊内部、左右留白对称紧贴（Layer-0 `InlineContent::Pill` + Parley 真实测宽）；
3. **Dark `MarkdownComposer` 光标补全弹层**（`11`）：确认弹层自动为**暗色主题**、且每行具备 Raycast 风格的图标与描述信息；
4. **Light 模式（`06`）、Settings 弹窗（`04`）、Model Picker（`09`）、Mobile（`05`）、Right Panel（`07`）**：确认删除 `design/modal.rs` 与 `theme_portal` 后全部浮层在亮暗切换下表现 100% 正常。
