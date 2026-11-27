# Octoii v2.4 — Octara `0.0.5` 全栈 UI 重构、专用 Live 订阅流与 Inline-First 交互架构规格书

> **状态**：已确认方案（交由实施线程分 4 个 Wave 落地）
> **基线提交**：`ui` 分支 `578b589`（已完成桌面端完整 `RestartState` 持久化；本规格书 Wave A 将用更彻底的“专用 Live 订阅流”取代 `578b589` 中过渡性的 `LiveText` / `durable_revision` / `Bridge.live`）
> **目标基座**：`octara = "0.0.5"` · `octara-kit = "0.0.5"` · `octara-icons = "0.0.5"` · `octara-host-native = "0.0.5"` · `octara-inspect = "0.0.5"` · `octara-markdown = { version = "0.0.5", features = ["highlight", "math", "media", "composer"] }`（已全部发布至 `crates.io`；本地只读源码参考路径：`/Users/devxiyang/code/octoii-works/octara`）
> **硬性约束**：严格遵循 `AGENTS.md`（零向后兼容、零布尔标志参数、Clean Code、KISS/YAGNI、一个概念只在一处实现、内联 `#[cfg(test)] mod tests`）。

---

## 0. 核心架构决议与视觉不变量

### 0.1 五大架构支柱
1. **专用 Live 订阅流（彻底解耦持久态与实时流）**：`ReactiveStore` 回归 100% 纯持久态 + 本地焦点；所有高频实时流（LLM token、reasoning、工具进度、PTY 终端字节流）统一走 `RuntimeHandle::subscribe_live(thread)` 专用订阅流（带原子晚加入快照 `LiveSnapshot` + 增量 `LiveEnvelope`），在 UI 侧通过 Octara `0.0.5` 无锁 `TextStreamSink` 直接喂入 `TextBuffer` + `markdown_stream`。
2. **Octara `0.0.5` 响应式 `ThemePatch` + 原生 `SystemPreferences` + 198 处动态主题闭包彻底清零**：根节点单点 `.theme_patch(ThemePatch::scope(...))` 全树生效，删除 1s 轮询与 AppKit 亮暗/减动效 FFI，所有样式回归静态 `ColorToken` / `.alpha()` / `.mix()` / `When::Dark` / 编译期 `tw!()`。
3. **`octara-markdown 0.0.5` 全局作用域 SPI + 演进 `CardRef` 协议**：`CardRef` 升级为标准块指令 `:::view{id=...}\n:::` 与私有协议内联链接 `octoii-view://` / `octoii-thread://`；删除手写 Markdown 切分器；以 `BuildCx::provide` 注入全局 `MarkdownRenderer`、`BlockSlotRenderer`、`CodeHighlighter`，原生支持 LaTeX 数学公式、文件路径自动识别、动态内联 Pill 与 `StreamingPacer` + `StreamingEffects::Fade`。
4. **Inline-First 线程交互体验重塑**：线程消息里的交互（View 卡片、本轮变更摘要、内联 View/文件链接）默认在消息流内**就地展开 / 轻量预览**，不再动辄强制拉起右侧面板；右侧面板回归“按需打开的专注工作台”（多文件 Split Diff、完整文件树、提交/行级评论、长驻终端/浏览器）。
5. **`MarkdownComposer` 富输入与组件统一抛光**：Composer 全面升级为 `octara_markdown::MarkdownComposer`（光标锚定 `@`/`/` 浮层、原子引用 Pill、单次 Backspace 删除与原子撤销），并收口 Picker、Tab 悬停、Floating Details 与 `chrome_padding` 去重。

### 0.2 必须保持的视觉不变量
- `DetailsFloat` 保持独立浮动卡片形态（宽屏且右侧面板关闭时显示）。
- 默认主题名称保持为 **`Default`**（保留 9 套预设与 Codex 剪贴板导入/导出格式）。
- Markdown 正文字号保持 **`13–14px`**（默认 `14px`），标题克制缩放且 **`H1 ≤ 14.5px`**（不产生文档式巨大标题）。
- 对话区保持**无边框编辑流（borderless editorial stream）**阅读质感。
- 代码块复制按钮保持**纯图标按钮**（Copy → Check 绿色反馈），行内代码保持克制背景（`mix(surface, ink, 0.032)` 视觉层级）。

---

## 1. 支柱一：专用 Live 订阅流（彻底剥离 `ReactiveStore` 中的实时流）

### 1.1 根因分析
当前架构存在双重冗余与高频写放大：
- `ReactiveStore` 把低频持久态（Siphon Prolly-tree diffs：`Catalog` / `Thread`）和高频瞬态流（`TokenDelta` / `ReasoningDelta` / `ToolProgress` / `TerminalChunk`）混装在同一个 `watch::Sender<Arc<Projection>>` 里；
- 即便 `578b589` 引入了 `LiveText` 与 `durable_revision`，每个 token 仍触发 `Arc::make_mut(Projection)` + `BTreeMap` 节点复制 + 唤醒全局 `watch` + `Bridge::apply` 遍历线程表；
- 同时 `octoii-daemon` 的 `Request::WatchThread` 仅转发后续增量，没有晚加入初始快照（late-join snapshot），且 `ipc::client` 在 `open_thread` 时为每个打开过的线程都常驻一条 UDS 连接。

### 1.2 目标数据流拓扑

```text
持久态通道（低频，Siphon 真源）:
  Siphon Scope diffs ──► ReactiveStore (watch<Arc<Projection>>, 零 live 字段)
                              │
                              ▼
                        octoii-ui::Bridge (catalog / summaries / threads / approvals)

实时流通道（高频，按需订阅，零 Projection 克隆）:
  Runner / PTY ──► Node::live(thread) (LiveEventBus + 原子 LiveSnapshot 状态)
                        │
       ┌────────────────┴────────────────┐
       ▼ (InProcess)                     ▼ (LocalDaemon: 按需 UDS Request::WatchThread)
  LiveSubscription                 Event::LiveSnapshot ──► Event::Live(envelope)*
  { snapshot, receiver }                 │
       └────────────────┬────────────────┘
                        ▼
             RuntimeHandle::subscribe_live(thread)
                        │
                        ▼
        octoii-ui::thread::live::ThreadLiveHub (per-thread BuildCx::provide)
          ├── TokenDelta     ──► TextStreamSink::try_send() ──► TextBuffer ──► markdown_stream
          ├── ReasoningDelta ──► TextStreamSink::try_send() ──► TextBuffer ──► markdown_stream
          ├── ToolProgress   ──► StateList<String, String> (live_tools)
          └── TerminalChunk  ──► per-terminal 256 KiB ring  ──► 右侧终端页 & 行内终端卡共享
```

### 1.3 各层具体契约变更

#### A. `crates/octoii-core/src/stream.rs`
1. 新增 `TerminalTail` 与 `LiveSnapshot`（均派生 `Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize`）：
   ```rust
   pub const TERMINAL_BUFFER_LIMIT: usize = 256 * 1024;

   #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
   pub struct TerminalTail {
       pub offset: u64,
       pub bytes: Vec<u8>, // 最多保留末尾 256 KiB
   }

   #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
   pub struct LiveSnapshot {
       pub sequence: u64,
       pub generation: Option<u64>,
       pub committed_watermark: u64,
       pub committed_generation: Option<u64>,
       pub text: String,
       pub reasoning: String,
       pub tools: BTreeMap<String, String>,
       pub terminals: BTreeMap<String, TerminalTail>,
   }

   pub struct LiveSubscription {
       pub snapshot: LiveSnapshot,
       pub receiver: LiveReceiver,
   }
   ```
2. `LiveEventBus` 内部维护轻量 `Mutex<LiveState>`（仅在 `publish` / `commit_turn` / `subscribe_with_snapshot` 时持有极短锁，绝不在锁内做任何 IO 或 await）：
   - `publish(&self, event: LiveEvent)`:
     - 分配单调递增 `sequence`（在锁内完成，保证 `snapshot.sequence` 与信箱内事件顺序严格一致，杜绝乱序或漏帧）。
     - 若事件为 `TokenDelta` / `ReasoningDelta` / `TurnStateChanged` 且属于已提交旧 generation 或 `sequence <= committed_watermark`，忽略状态累加。
     - 更新 `LiveState`：
       - `TokenDelta(s)` → `state.text.push_str(&s)`（单线程/低竞争下追加，轮次结束 `clear` 复用容量；不克隆整个字符串）
       - `ReasoningDelta(s)` → `state.reasoning.push_str(&s)`
       - `ToolProgress { call_id, message }` → `state.tools.insert(call_id, message)`
       - `TerminalChunk { terminal, data }` → 更新 `TerminalTail`（`VecDeque<u8>` 环形缓冲上限 `256 KiB` + 累加 `offset`）
       - `TurnStateChanged { phase }` if `phase == "running_llm"` → 更新 `active_generation` 并清空 `text` / `reasoning`
     - 将 `Arc<LiveEnvelope>` 无锁推入所有活跃订阅者的 `ArrayQueue` 并唤醒 `AtomicWaker`。
   - `commit_turn(&self, generation: Option<u64>, watermark: u64)`：
     - 当持久态提交 `AssistantTurn` / `TurnCancelled` / `TurnFailed` 时由 `session.rs`（及 `runner/`）调用：推进 `committed_watermark` / `committed_generation`；若该提交覆盖当前 `active_generation`，清空 `text` / `reasoning` / `tools`。
   - `subscribe_with_snapshot(&self) -> LiveSubscription`：
     - **先**注册新 `Mailbox` 到 `subscribers`，**再**加锁读取 `LiveSnapshot`（含当前 `sequence`）。
     - 消费方在循环中丢弃 `envelope.sequence <= snapshot.sequence` 的重复帧，确保**既不丢一字节也不重复一字节**。
   - 保留 `subscribe(&self) -> LiveReceiver` 给无需初始快照的轻量测试/调用方。

#### B. `crates/octoii-runtime/src/reactive.rs`（彻底纯净）
1. **删除** `LiveText`、`LiveChunk`、`LiveProjection`、`ThreadProjection.live`、`ThreadProjection.durable_revision`、`ReactiveStore::envelope()`、`ReactiveStore::live()`。
2. `ThreadProjection` 保留纯持久字段，并直接持有两个轻量持久水位字段（供 UI 与专用 live 流对齐消重）：
   ```rust
   #[derive(Clone, Default)]
   pub struct ThreadProjection {
       pub meta: Option<ThreadMeta>,
       pub phase: AgentPhase,
       pub pending_approval: Option<ApprovalRequest>,
       pub active_watches: Arc<BTreeMap<WatchId, WatchRecord>>,
       pub active_window_start: u64,
       pub events: Arc<BTreeMap<u64, Arc<ThreadEvent>>>,
       pub history_revision: u64,
       pub views: Arc<BTreeMap<String, Arc<DurableView>>>,
       pub artifacts: Arc<BTreeMap<String, Arc<ArtifactManifest>>>,
       /// 持久态已提交的 live 水位（来自 AgentState.live_watermark 与 AssistantTurn）。
       pub committed_watermark: u64,
       /// 持久态已提交的最后一代次（来自 AssistantTurn / TurnCancelled / TurnFailed）。
       pub committed_generation: Option<u64>,
   }
   ```
3. `bind_thread` / `prepare_thread_binding` 签名移除 `live: &LiveEventBus` 参数，仅订阅 Siphon `ScopeBinding`。
4. 在 `crates/octoii-runtime/src/session.rs`（以及提交持久 `AssistantTurn` / `TurnCancelled` / `TurnFailed` 处）调用 `thread.live.commit_turn(generation, watermark)`。

#### C. `crates/octoii-runtime/src/ipc.rs`、`ipc/client.rs`、`facade.rs` 与 `crates/octoii-daemon/src/ipc.rs`
1. `ipc::Event` 扩展：
   ```rust
   #[derive(Serialize, Deserialize)]
   pub enum Event {
       ScopeChanged(#[serde(with = "WireScopeId")] ScopeId),
       PeerPath { peer: String, path: Option<PeerPath> },
       LiveSnapshot(LiveSnapshot),
       Live(#[serde(with = "WireEnvelope")] LiveEnvelope),
   }
   ```
2. `crates/octoii-daemon/src/ipc.rs` (`Watch::Thread`)：
   - 调用 `let LiveSubscription { snapshot, mut receiver } = node.live(&thread).subscribe_with_snapshot();`
   - 发送 `Reply::Ok(Response::Ack)` → 立即发送 `Event::LiveSnapshot(snapshot)` → 循环读取 `receiver.recv_envelope()`，仅转发 `envelope.sequence > initial_seq` 的 `Event::Live(envelope)`。
3. `crates/octoii-runtime/src/ipc/client.rs`：
   - `open_thread` **不再**提前建立 `WatchThread` UDS 长连接！`BoundThread` 仅维护持久态 `ProjectedScope`。
   - `Command::Live(thread, done)` 按需建立/复用该线程的 `WatchThread` UDS 订阅：
     - 方案最简且干净：每次 `subscribe_live(&thread)` 直接打开一条专属 `WatchThread(thread)` UDS 流，读取首帧 `Event::LiveSnapshot`，构造局部 `LiveEventBus::new(LIVE_CAPACITY)` + `LiveReceiver`，启动轻量转发 task，将后续 `Event::Live(envelope)` 推送到该 `LiveReceiver`；当调用方 drop `LiveReceiver` 时，检测到无活跃订阅者（`bus.has_subscribers() == false`）即自动退出转发 task 并关闭 UDS 连接！
     - 优点：零全局引用计数泄漏风险、线程切换瞬间释放旧 UDS 连接、晚加入自动拿原子 `LiveSnapshot`。
4. `RuntimeHandle::subscribe_live(&self, thread: &str) -> Result<LiveSubscription>`：
   - InProcess 模式直接返回 `self.node.live(&thread).subscribe_with_snapshot()`；
   - LocalDaemon 模式返回上述按需 UDS `LiveSubscription`；
   - 同步更新 `apps/octoii-cli/src/main.rs:956` 与 `crates/octoii-daemon/src/ipc.rs:538` 调用点（直接解构 `LiveSubscription { mut receiver, .. }`，零兼容垫片）。

#### D. `crates/octoii-ui` 的 `ThreadLiveHub`（无锁 `TextStreamSink`）
1. 删除 `crates/octoii-ui/src/bridge.rs` 中的 `SharedLive`、`Bridge.live`、`Bridge::live()`。`Bridge::apply` 仅比较 `!Arc::ptr_eq(previous, thread)` 更新 `self.threads`。
2. 新增 `crates/octoii-ui/src/thread/live.rs`，定义 `#[derive(Clone, Copy)] pub(crate) struct ThreadLiveHub` 并在 `thread::thread(...)` 作用域中通过 `b.provide(hub)` 注入（同时向同线程的右侧面板 / 行内终端卡共享，若右侧面板在 `thread::thread` 之外挂载则提升至 `shell::root` 中按当前 `thread_id` keyed 创建并 `b.provide`！**推荐：在 `shell/mod.rs` 对当前选中线程建一个轻量 `ThreadLiveHub` 或由 `App` 持有每线程按需 hub 句柄，确保 `transcript` 与 `right-panel` 共享同一条 `subscribe_live` 连接**）：
   - 字段：
     - `text_buffer: TextBuffer` + `text_finished: Signal<bool>`
     - `reasoning_buffer: TextBuffer` + `reasoning_finished: Signal<bool>`
     - `tools: StateList<String, String>`
     - `terminals: StateList<String, TerminalStreamState>`（每 terminal 持有 `Arc<VecDeque<u8>>` + `offset: u64`，与 `views/terminal.rs` 现有 `LiveRows` 增量 UTF-8/ANSI 解码器无缝对接）
     - `has_live: Memo<bool>`（`!text_empty || !reasoning_empty || len(tools) > 0`）
   - 驱动任务（1 个 `b.spawn("Thread live stream", ...)`）：
     - 创建无锁 `text_sink = b.text_stream(text_buffer, 256)` 与 `reasoning_sink = b.text_stream(reasoning_buffer, 256)`。
     - 调用 `runtime.subscribe_live(&thread_id).await` 拿到 `LiveSubscription { snapshot, mut receiver }`。
     - **种子初始化**：对比持久态 `(committed_generation, committed_watermark)`，若 `snapshot` 尚未被持久态覆盖，则把 `snapshot.text` / `snapshot.reasoning` / `snapshot.tools` / `snapshot.terminals` 写入对应 buffer / `StateList`。
     - **流式循环**：
       - `LiveEvent::TokenDelta(delta)` → 若未过期，直接 **`let _ = text_sink.try_send(delta);`**（若 ring 偶发满，退回 `task.write(|w| w.append_text(text_buffer, &delta))` 保证零丢字！）；更新 `has_text` 仅在首次非空时触发一次。
       - `LiveEvent::ReasoningDelta(delta)` → 同上送入 `reasoning_sink`。
       - `LiveEvent::ToolProgress { call_id, message }` → `task.write` 更新 `tools` `StateList`。
       - `LiveEvent::TerminalChunk { terminal, data }` → `task.write` 增量更新 `terminals` 对应行（只触发该 terminal 行的订阅者）。
       - `LiveEvent::TurnStateChanged { phase }` if `phase == "running_llm"` → 重置 `active_generation`、清空 `text_buffer` / `reasoning_buffer`、设 `text_finished = false` / `reasoning_finished = false`。
       - `Err(LiveRecvError::Lagged(_))` → 重新调用 `runtime.subscribe_live(&thread_id)` 做一次无损快照 resync！
     - **与持久态无缝交接**：`b.watch` 监听持久态 `ThreadProjection` 的 `(committed_generation, committed_watermark)`；一旦持久态覆盖当前 `active_generation`（即 `AssistantTurn` / `TurnCancelled` / `TurnFailed` 已落入 `events`），设 `text_finished = true` / `reasoning_finished = true`，并清空 `text_buffer` / `reasoning_buffer` / `tools`（此时持久行已就位，零闪烁、零重复显示）。

---

## 2. 支柱二：Octara `0.0.5` 升级、响应式 `ThemePatch` 与 198 处动态主题闭包清零

### 2.1 依赖升级
- 根 `Cargo.toml`：
  ```toml
  octara = "0.0.5"
  octara-kit = "0.0.5"
  octara-icons = "0.0.5"
  octara-host-native = "0.0.5"
  octara-inspect = "0.0.5"
  octara-markdown = { version = "0.0.5", features = ["highlight", "math", "media", "composer"] }
  ```
- `crates/octoii-ui/Cargo.toml`：添加 `octara-markdown.workspace = true`。
- 同步更新 `AGENTS.md` 中的 Octara 版本说明（`0.0.4` → `0.0.5` + `octara-markdown 0.0.5`）。
- 验证 `[profile.test.package.octoii-ui] opt-level = 1` 是否仍需保留（若 macOS `ld` 无 `__eh_frame` 报错可测试移除，若需要则保留）。

### 2.2 原生 `SystemPreferences` 与 `PlatformBridge` 瘦身
1. **`crates/octoii-ui/src/lib.rs`**：
   - 从 `PlatformBridge` trait 中**彻底删除**：`system_theme()`、`system_reduce_motion()`、`close_window()`。
   - `octoii_ui::app(runtime, platform)` 创建 `WindowOptions` 时不再调用 `platform.system_theme()`（初始 `WindowOptions.theme` 使用 `settings.theme(ThemeVariant::Light)` 作为兜底，首帧挂载立即由 `b.system_preferences()` + `.theme_patch(...)` 对齐系统真实主题）。
   - `WindowOptions::material` 仍由 `settings` 决定（默认 `Vibrancy(Sidebar)`，opaque 为 `Opaque`）。
2. **`crates/octoii-ui/src/shell/state.rs`**：
   - 删除 `b.spawn("System appearance", ...)` 1 秒轮询后台任务！
   - 使用 Octara `0.0.5` 原生 `let prefs = b.system_preferences();`：
     - `system: Memo<ThemeVariant>` = `b.memo(move |r| match r.get(prefs).color_scheme { ColorScheme::Dark => ThemeVariant::Dark, ColorScheme::Light => ThemeVariant::Light })`
     - `reduce_motion: Memo<bool>` = `b.memo(move |r| { let sys = r.get(prefs).reduced_motion; r.with(theme, |t| t.reduce_motion.enabled(sys)) })`
     - `active_theme: Memo<Theme>` = `b.memo(move |r| { let sys = r.get(system); r.with(theme, |t| t.theme(sys)) })`
3. **`apps/octoii-desktop/src/macos/platform.rs` & `Cargo.toml`**：
   - 删除 `system_theme()`（`NSAppearanceNameAqua` / `NSApplication::effectiveAppearance`）和 `system_reduce_motion()`（`NSWorkspace::accessibilityDisplayShouldReduceMotion`）的 AppKit FFI 实现，清理不再使用的 `objc2-app-kit` / `objc2-foundation` feature。
   - `apps/octoii-desktop/src/macos.rs`：保留 `578b589` 的完整 `RestartState` 持久化，并确认 `WindowDefinition::on_close_request` 或 `WindowMemory::drop` 能在窗口关闭瞬间立即落盘无待刷状态。
4. **`apps/octoii-desktop/src/ui_tests.rs`**：
   - 将测试里 mock `PlatformBridge::system_theme` 切换亮/暗色的代码迁移为调用 Octara `0.0.5` 的 `driver.app_mut().set_system_preferences(SystemPreferences { color_scheme: ColorScheme::Dark, .. })`（同时直接测试系统偏好热切换无需重启窗口！）。

### 2.3 根节点响应式 `.theme_patch(...)` 与 198 处动态闭包清零
1. **`crates/octoii-ui/src/theme.rs`**：
   - **Token 瘦身**：移除冗余自定义 Token `POPOVER`（全部改为内置 `ColorToken::SurfaceElevated`）与 `SELECTED`（全部改为内置 `ColorToken::SurfaceSelected`）。仅保留 5 个真实领域 Token：`SIDEBAR`、`WELL`、`DIFF_ADDED`、`DIFF_REMOVED`、`SKILL`。
   - 确保 `CodexThemeSpec::theme_with_ui_size()` 正确设置所有 21 个内置 `ColorToken`（含 `SurfaceElevated`、`SurfaceSelected`、`BorderSubtle`、`BorderStrong`、`TextSubtle` 等）+ 5 个领域 `CUSTOM` Token + `font_sans` / `font_mono` + `text_scale` + `shadow`。
2. **`crates/octoii-ui/src/shell/mod.rs`**：
   - 在根 `col().test_id("octoii")` 上挂载：
     ```rust
     .theme_patch(move |r| ThemePatch::scope(r.get(app.appearance.active_theme)))
     ```
   - 因为 Octara `0.0.5` 的 `tree.theme_at(node)` 沿逻辑父链向上查找，这一行代码会自动让**全部后代元素、Popover/Dialog 浮层、`octara-kit` 控件、`octara-markdown` 文档与 Overlay Scrollbar** 全部实时响应主题、对比度、字号和字体切换！
3. **清零全部 198 处动态闭包**（跨 26 个文件）：
   - **彻底删除**：
     - `App::color(&self, r, token)`
     - `App::code_family(&self, r)`
     - `App::control_motion(&self, r)`
     - `design::surface::themed_color(app, token)`
     - `design::controls::themed_control(app, control)`
   - **替换为 0.0.5 声明式原语**：
     - `.bg(themed_color(app, ColorToken::Surface))` → `.bg(ColorToken::Surface)` 或 `.tw(tw!("bg-surface"))`
     - `.border_color(move |r| app.color(r, ColorToken::Border).multiply_alpha(0.65))` → `.border_color(ColorToken::Border.alpha(0.65))`
     - `.bg(move |r| mix(app.color(r, ColorToken::Background), app.color(r, WELL), 0.72))` → `.bg(ColorToken::Background.mix(WELL, 0.72))`
     - `.text_family(app.code_family(r))` → `.text_family(FontFamilyToken::Mono)`
     - 根据 `dark` 布尔值手写 `style_with` 分支（如 `composer/mod.rs` 卡片背景/边框/阴影）→ `.bg(ColorToken::Surface).dark(|s| s.bg(WELL))` + `.border_color(ColorToken::Border.alpha(0.72)).dark(|s| s.border_color(ColorToken::Border.alpha(0.55)))` + `When::Dark`！
     - 唯一仍需 `app.appearance.reduce_motion` 的地方是显式 `StyleProp::ColorMotion` / `StreamingEffects`（且 `octara-kit` 控件本身已感知 `SystemPreferences.reduced_motion`）。
     - 唯一仍需读取 `Color` 数值的纯绘制场景是 `design/controls.rs::slider_control` 的 `canvas(...)`（可从 `r.with(app.appearance.active_theme, |t| t.get(...))` 读取，或直接改用 `octara_kit` / 声明式 track+thumb `row` 消除 `canvas`！**推荐改为声明式 `row`/`el` 实现 slider track+thumb，连 `canvas` 的手算颜色读取一并消灭**）。

---

## 3. 支柱三：`octara-markdown 0.0.5` 全局 SPI 与演进 `CardRef` 协议

### 3.1 演进 `octoii-core::view::CardRef` 协议
在 `crates/octoii-core/src/view.rs` 彻底替换旧的 `:view{id=...}` / `::view{id=...}` / `:thread{id=...}` 自定义文法（零向后兼容）：

| 语义 | 新标准语法 | 渲染机制（`octara-markdown 0.0.5` 原生解析） |
|---|---|---|
| 块级视图卡 (`BlockView`) | `:::view{id=<id>}\n:::` | 原生解析为 `BlockSlot::Directive { name: "view", attrs: [("id", "<id>")], .. }`，**流式输出期间即可实时挂载** |
| 内联视图引用 (`InlineView`) | `[标题](octoii-view://<id>)` | 原生解析为私有协议链接，通过 `LinkPillContent` 渲染为动态内联 Pill（实时追踪 `DurableView.title` + 图标），且与 `MarkdownComposer` 原子 Pill 100% 同构 |
| 内联线程引用 (`Thread`) | `[标题](octoii-thread://<id>)` | 同上，实时追踪 `ThreadSummary.title` + 线程图标，点击切换线程 |
| 内联文件引用（Composer 产生） | `[@path](octoii-file://<path>)` | 私有协议原子 Pill，点击就地预览或打开工作区文件 |

具体 API 设计（`crates/octoii-core/src/view.rs`）：
- `pub const VIEW_SCHEME: &str = "octoii-view://";`
- `pub const THREAD_SCHEME: &str = "octoii-thread://";`
- `pub const FILE_SCHEME: &str = "octoii-file://";`
- `CardRef`:
  - `CardRef::from_url(url: &str) -> Option<Self>`（解析 `octoii-view://<id>` → `InlineView(id)`，`octoii-thread://<id>` → `Thread(id)`；校验 `<id>` 非空且仅含 `[A-Za-z0-9_-]`）
  - `CardRef::from_directive(name: &str, attrs: &[(impl AsRef<str>, impl AsRef<str>)]) -> Option<Self>`（解析 `name == "view"` 且含合法 `id` 属性 → `BlockView(id)`）
  - `CardRef::url(&self) -> String`（返回 `octoii-view://<id>` / `octoii-thread://<id>`）
  - `CardRef::markdown_link(&self, label: &str) -> String`（生成标准 `[label](octoii-view://<id>)` / `[label](octoii-thread://<id>)`）
  - `Display` & `FromStr`：
    - `BlockView(id)` ↔ `":::view{id=<id>}\n:::"`
    - `InlineView(id)` ↔ `"octoii-view://<id>"`
    - `Thread(id)` ↔ `"octoii-thread://<id>"`
- 同步更新 `apps/octoii-desktop/src/ui_tests.rs:1685`（将 `::view{id=CAPTURE_VIEW_ID}` 改为 `:::view{id=CAPTURE_VIEW_ID}\n:::`，并在截图用例中同步覆盖内联 `octoii-view://` Pill 与 LaTeX 数学公式）。

### 3.2 全局作用域 Markdown SPI 体系（`crates/octoii-ui/src/prose.rs`）
删除每个消息重复构造 `MarkdownConfig` 的做法，改为在线程作用域（`thread::thread`）调用一次 `prose::provide(b, app, thread_id)` 注册三大 `0.0.5` SPI：

1. **`Arc<dyn CodeHighlighter>` (`OctoiiCodeHighlighter`)**：
   - 包装现有 `crates/octoii-ui/src/syntax.rs`，统一应用 `HIGHLIGHT_BYTE_LIMIT = 64 * 1024`。
   - **关键细节**：`syntax.rs` 原本按 `ThemeVariant` 硬编码 RGB 色值。升级后让 `syntax.rs` 的 token 颜色直接映射至语义 `ColorToken`（或 `ColorToken::mix(...)`），或保留按当前明暗高对比调色板并在 `BlockSlot::Code` 中按 `active_theme` 响应式渲染！
     - 推荐：把 `syntax.rs` 的 6 类词法高亮映射到 `ColorValue` / `ColorToken`（如 keyword → `SKILL`、string → `DIFF_ADDED`、comment → `ColorToken::TextMuted`、type → `ColorToken::Info`、number → `ColorToken::Warning`、punct → `ColorToken::TextSubtle`），这样 `CodeHighlighter::highlight(&self, lang, code) -> Option<Vec<Rich>>` 完全是纯函数、主题无关，切换主题时零重新词法分析，100% 跟随 `ThemePatch` 实时变色！
2. **`Arc<dyn BlockSlotRenderer>` (`OctoiiSlotRenderer`)**：
   - `BlockSlot::Directive { name, attrs, .. }` 且 `name.as_ref() == "view"`：提取 `id` 属性 → 渲染新版**行内可展开 `cards::inline_view_card(cx, app, &thread, id)`**（见 §4.1）！
   - `BlockSlot::Code { info, code, is_complete, .. }`：渲染 Octoii 克制无边框代码块（`bg(WELL)`、左侧语言小标 + 右侧纯图标 Copy→Check 按钮 + 复用 `CodeHighlighter` 的行级增量高亮与横向滚动），保持既有视觉一致性并支持流式零重建更新。
   - 其他 slot（`Math` / `Image` / `Video` / `StandaloneLink`）返回 `None`，交给 `octara-markdown` 内置渲染器处理（内置向量 LaTeX `BuiltinMathRenderer` 自动生效！）。
3. **`Arc<dyn MarkdownRenderer>` (`MarkdownConfig::chat()`)**：
   - `.theme_with(move |r| r.with(app.appearance.prose_theme, |p| p.theme))`：
     - 保持 `body_size`（默认 `14px`）、`H1 ≤ 14.5px`、`block_gap: px(10.0)`、`line_height: 1.55`、`InlineCodeStyle` 使用 `ColorToken::Background.mix(ColorToken::Text, 0.032)` 与 `ColorToken::Text.mix(ColorToken::TextMuted, 0.15)`、`padding_x: 3.0, padding_y: 1.0, radius: 3.5`。
   - `.parse_options(ParseOptions { math: true, ..ParseOptions::default() })`（开启 `$...$` 行内公式与 `$$...$$` 块级公式）。
   - `.text_recognizer(TextRecognizer::new().file_paths(recognize_workspace_path))`：自动将正文中裸写的 `src/lib.rs:42`、`./Cargo.toml#L10-L20` 识别为可点击 `octoii-file://...` 链接。
   - `.link_variant_rules(...)`：为 `octoii-view://`、`octoii-thread://`、`octoii-file://` 定义统一的轻量内联 Pill 样式（圆角胶囊 + 微妙底色）。
   - `.link_pill_content(move |r, url| ...)`：
     - `octoii-view://<id>` → 从 `app.data.thread(r, &thread)` 实时读取 `view.title` + `view_kind_glyph(view.kind())` 图标 + `ColorToken::Accent` 浅色调；
     - `octoii-thread://<id>` → 从 `app.data.summaries` 实时读取线程标题 + `icons::MESSAGE_SQUARE` 图标；
     - `octoii-file://<path>` → 显示紧凑文件名（或相对路径）+ `icons::FILE_CODE` 图标。
   - `.on_link(move |w, event: &LinkEvent| activate_link(w, app, &thread, event))`：
     - `http://` / `https://` → 返回 `false` 交给宿主默认浏览器打开；
     - `octoii-thread://<id>` → `app.select(w, &id)` 切换线程；
     - `octoii-view://<id>` & `octoii-file://<path>` → 见 §4.3（默认触发行内快速预览，修饰键 `Cmd/Ctrl` 直接在右侧面板打开！）。
   - `.streaming_effects(...)`：默认 `StreamingEffects::Fade { duration_secs: 0.14 }`，当 `reduce_motion` 为真时降级为 `StreamingEffects::None`。

### 3.3 清理与迁移清单
- **彻底删除** `crates/octoii-ui/src/thread/cards.rs` 中全部字符串切分逻辑：`message_prose` 的 `Doc` 扫描、`reference_context`、`markdown_fragment`、`card_paragraph`、`paragraph_cards`（约 160 行脆弱逻辑完全消失！）。
- 所有静态消息正文（用户消息、助手回复、思考过程、压缩摘要、Approval 提问、Surface Detail）统一直接调用 `octara_markdown::markdown(b, source)`（自动继承当前作用域的 `MarkdownRenderer` / `BlockSlotRenderer` / `CodeHighlighter`）！
- 流式助手正文与流式思考过程统一调用：
  ```rust
  octara_markdown::markdown_stream(
      b,
      hub.text_buffer,
      hub.text_finished.read_only(),
      StreamingOptions {
          filter: StreamingFilter::default(),
          effects, // Fade { duration_secs: 0.14 } 或 reduce_motion 时 None
          pace: true,
      },
  )
  ```
- `message.rs::markdown_copy` 从 `octara_kit::markdown::Doc` 迁移到 `octara_markdown::DocumentStore::new(false, ParseOptions::default())`。

---

## 4. 支柱四：Inline-First 线程交互体验重塑

> **设计原则**：阅读对话流时，用户的注意力锚点就在当前消息里。查看一个小型 Diff、一段代码引用、一份 Checklist/Metrics Surface、一次本轮改动摘要或一段终端输出，**都不应该把当前视线打断并强行劈开半个屏幕**。
> **默认就地展开 / 轻预览（Inline-First），只有当用户需要深度编辑、分栏对比、全局文件树或提交变更时，才主动点 `Open in panel ↗` 提升到右侧工作台（Panel-on-Demand）**。

### 4.1 交互一：`:::view{id=...}` 块级视图卡改为“行内可展开卡片”
替换当前 `thread/cards.rs::view_card`（以前点击整张卡片必开右侧面板）：
- **卡片头部（Collapsed / Expanded 共享）**：
  - 左侧细竖线（`w(1.5)`, `bg(ColorToken::Border.alpha(0.65))`）+ 视图类型图标 + 标题（`13px`, weight `500`）+ 副标题（路径 / 分支范围 / Revision）+ 折叠指示箭头（`CHEVRON_RIGHT` / `CHEVRON_DOWN`）。
  - 主点击区（`test_id("thread-view-{id}")`）：**切换该卡片的行内展开状态**（局部 `expanded: Signal<bool>`；其中短小结构化内容如 `ViewKind::Surface` 的 `Checklist` / `Metrics` 可默认展开 `true`，其余默认折叠 `false`！）。
  - 右侧次要纯图标按钮（`test_id("thread-view-panel-{id}")`, `icons::PANEL_RIGHT` 或 `icons::ARROW_UP_RIGHT`, tooltip `"Open in panel"`）：按需把该 View 打开到右侧面板（点击不冒泡触发折叠）。
- **行内展开体（按需懒加载，复用 `views/` 底层渲染模块，零重复逻辑）**：
  - 统一装入安静的 `disclosure_branch` 容器（无厚重卡片边框、柔和左导引线、`max_h(360.0)` 内部纵向滚动，展开/收起由外层 `maintain_scroll_anchor(true)` 保证零跳动）：
  - **`ViewKind::Diff`**：懒调用 `runtime.workspace_diff_revisions` / `workspace_diff`，渲染紧凑的**行内单栏语法高亮 Unified Diff**（带文件头与 `+N −M` 计数，抽取共享函数供 `views/diff.rs` 与行内卡片复用）。
  - **`ViewKind::File`**：懒调用 `runtime.workspace_file`，渲染带行号的语法高亮代码片段（若存在 `start_line..end_line` 则精准切片并自动上下保留 3 行上下文；否则预览前 80 行 + `Open full file in panel ↗`）。
  - **`ViewKind::Surface`**：直接复用 `views::surface::surface_inline` 渲染 `Detail`（内联 Markdown + metadata）、`Table`、`Metrics`、`Checklist`（不含右侧面板外框）。
  - **`ViewKind::Artifact`**：展示清单文件列表，单文件时直接内联预览内容（文本/代码片段或图片缩略图），多文件时点击文件项就地切换预览。
  - **`ViewKind::Terminal`**：直接订阅 `ThreadLiveHub` 对应 terminal 的增量流，渲染紧凑实时终端输出（`max_h(260.0)`, `follow_tail()`, ANSI 剥离）。
  - **`ViewKind::Browser`**：展示当前页面 URL / 标题与最新截图（如有）+ `Open in panel ↗`。

### 4.2 交互二：本轮变更摘要 `turn-change-summary` 改为“行内可展开 Diff 列表”
重构 `crates/octoii-ui/src/thread/mod.rs::turn_changes`：
- 折叠态保持克制单行：`FILE_DIFF` 图标 + `1 changed file` + `+3 −1` + `CHEVRON_RIGHT`/`CHEVRON_DOWN`（保留 `test_id("turn-change-summary")`）。
- **点击 `turn-change-summary` 直接在对话流下方行内展开**：
  - 缓存已拉取的 `Arc<WorkspaceDiff>`（避免点击展开时二次请求 `workspace_diff(DiffScope::LastTurn)`！）。
  - 展示本轮改动文件列表，每行显示文件路径 + `+added −removed` + 展开箭头；
  - 若本轮仅改动 1 个文件，**自动展开该文件的紧凑行内 Diff**；多文件时点击任意文件行就地手风琴展开其 Diff。
  - 展开区顶部提供安静的 **`Review in panel ↗`** 按钮（`test_id("turn-change-open-panel")`），一键进入右侧面板进行 Split Diff、行级评论、Revert 或 Commit。

### 4.3 交互三：内联链接（`octoii-view://` 与文件路径 `src/lib.rs:42`）的 Inline Quick-Peek
当用户点击正文中的 `octoii-view://<id>` Pill 或自动识别的 `src/lib.rs:42` 文件链接时：
- **修饰键 `Cmd/Ctrl + Click`**：直接打开右侧面板对应 View / 文件行（保留高频键盘党直达路径）。
- **普通单击**：
  - 在当前线程底部（或锚定轻量浮层 `InlinePeek` — 挂载在消息流末尾 / 顶部安静的悬浮抽屉条，或直接以 `PopoverState` 锚定）展示该 View / 文件对应行号上下文的**只读快速预览**（带 `Open in panel ↗` 与关闭按钮 `Esc`），**不强制挤占对话阅读宽度**！
  - 注：因为 `LinkEvent` 提供了 `url` 及触发上下文，若无法精准拿到单条 inline span 的屏幕 rect 作为 Popover 锚点，可采用**线程内联浮层卡片（anchored bottom-above-composer peek sheet 或 modal-less floating peek card，支持 `Esc` 关闭 + `Open in panel ↗`）**，视觉上完全不改变消息流排版宽度，且 100% 可测试（`test_id("thread-inline-peek")`）。
  - 现有 User Message 中的 `message-view-ref-*` 已经使用 `popover` 行内预览，只需让其内部预览复用同一套轻量组件并保留 `Open in panel ↗`。

### 4.4 交互四：右侧面板职责清晰化
经过上述重塑，右侧面板仅在以下明确意图下打开：
1. 点击顶栏 `Changes`（`thread-changes`）或 `Panel` 开关（`thread-panel-toggle` / `⌘\`）；
2. 点击任意行内卡片、变更摘要或 Quick-Peek 上的 **`Open in panel ↗`**；
3. `Cmd/Ctrl + Click` 正文中的 View / 文件链接；
4. 在 `DetailsFloat` 中点击工作区文件/变更/Artifact 入口（或在窄屏 Compact 模式下需要全屏查看时）。

> **测试同步要求**：更新 `apps/octoii-desktop/src/ui_tests.rs` 中原先断言“点击 `thread-view-*` 或 `turn-change-summary` 直接弹出 `right-panel`”的测试：拆分为明确验证两步——(1) 单击卡片/摘要在流内展开预览且 `right-panel` 保持关闭；(2) 点击 `Open in panel ↗` 后正确打开 `right-panel` 对应 tab。

---

## 5. 支柱五：`MarkdownComposer` 富输入与组件统一抛光

### 5.1 升级 `composer/mod.rs` & `composer/attachments.rs` 到 `octara_markdown::MarkdownComposer`
1. **删除旧的手写尾缀扫描器**：彻底删除 `composer/attachments.rs` 中的 `mention(draft)`（仅能匹配末尾 `@`）和内嵌横排 `mention_suggestions(...)` 行。
2. **接入 `MarkdownComposer`**：
   - 使用 `MarkdownComposer::bind_with_triggers(b, draft, [TriggerConfig::new('@'), TriggerConfig::new('/')])`。
   - 用 `.editor_with_completion(b, editor, suggestions, on_complete)` 挂载到现有 `textarea().test_id("composer")`，自动获得：
     - **光标锚定浮层**（`AnchorTarget::EditorCaret`），支持在多行文本任意中间位置触发，完整 `↑`/`↓`/`Enter`/`Esc` 键盘导航；
     - **原子引用 Pill**：所有非 `http`/`https`/`ftp`/`file` 的私有协议链接自动折叠为单一胶囊（光标吸附边界、单次 `Backspace` 整颗删除、单步 `⌘Z` 原子撤销）；
     - **实时行内 Markdown 高亮**（粗体、斜体、行内代码、链接）。
3. **补全源设计**：
   - **`@` 触发（仅 Thread 模式加载工作区文件；New Thread 模式可提供近期线程）**：
     - 活跃线程：`Completion::new(format!("@{title}"), CardRef::Thread(id).url())` → 插入 `[@title](octoii-thread://<id>)`
     - 当前线程 Views：`Completion::new(format!("@{title}"), CardRef::InlineView(id).url())` → 插入 `[@title](octoii-view://<id>)`
     - 工作区文件（懒加载 `runtime.workspace_files(&thread)` 缓存）：`Completion::new(format!("@{path}"), format!("octoii-file://{path}"))` → 插入 `[@path](octoii-file://<path>)`
   - **`/` 触发（快捷命令 + 已保存 Skills）**：
     - 内置命令通过 `Completion::action(label, key)` 触发：
       - `/changes` → 打开当前线程变更面板
       - `/files` → 打开工作区文件浏览器
       - `/new` → 新建线程
       - `/settings` → 打开设置
       - `/clear` → 清空当前输入草稿
     - 已保存 Skills（懒加载 `runtime.skills()`）：选中后将 Skill 指令或标题快捷插入/应用。
4. **键盘与提交兼容核对**：
   - `MarkdownComposer::editor_with_completion` 内部在浮层打开时会优先消费 `Up` / `Down` / `Enter` / `Escape`；确保我们的 `recall_message`（`Up`/`Down` 历史消息召回）与 `on_submit` 仅在 `composer.active_trigger()` 为 `None` 时生效，绝不与补全弹窗抢键！
   - 保留 `Cmd/Ctrl + Enter` 运行中入队（`app.queue`）、`on_file_drop` 拖拽附件、附件/ViewRef `removable_chip` 条与 `queued_strip`。

### 5.2 全量组件与代码整洁度收口
1. **统一 Picker 与 Popover 风格（`composer/controls.rs`、`settings/appearance.rs`、`palette.rs`、`views/diff.rs`）**：
   - 保持 `model_picker` 已打磨好的 Raycast 风格，将其余 Picker（`project_picker`、`effort_picker`、`mode_picker`、`preset_picker`、`scope_menu`）的触发按钮、浮层圆角/阴影/高亮行与 `PopupOptions` 统一收敛到 `design/surface.rs` + `ColorToken::SurfaceElevated` / `ColorToken::SurfaceSelected`。
2. **`panel/mod.rs` 去命令式 Hover 状态**：
   - 删除 `panel_tab` 中手动维护的 `hovered: Signal<bool>` 与 `on_hover` 回调，改用 Octara `0.0.5` `.group("tab")` + 关闭按钮 `.tw(tw!("opacity-0 group-hover/tab:opacity-100"))`（选中态保持可见）。
   - 去重 `panels()` / `builtin_tabs()`。
3. **`details.rs` 移除 `opacity(0.0)` 补丁**：
   - 删除 `details.rs:43-49` 的 `.opacity(if r.get(app.layout.settings_open) { 0.0 } else { 1.0 })` hack；验证 `settings_modal` 使用 `DialogState` 浮层已处于顶层 z-index，无需手动隐藏底层的 `DetailsFloat`。
4. **集中计算 `chrome_padding`**：
   - 在 `App` 初始化时计算一次 `chrome_padding: Memo<ChromePadding>` 并存入 `LayoutState`，替换 `thread/mod.rs`、`panel/mod.rs`、`sidebar/mod.rs`、`design/surface.rs` 中 4 处重复调用。
5. **共享浮动 Dock 外框**：
   - 在 `design/surface.rs` 提取 `floating_dock_card()`（静态 `ColorToken` + `When::Dark` + `State::FOCUS_WITHIN`），由 `composer/mod.rs` 与 `approval/dock.rs` 复用。
6. **统一 64 KiB 语法高亮上限**：
   - 将 `HIGHLIGHT_BYTE_LIMIT`（`64 * 1024`）提升到 `crates/octoii-ui/src/syntax.rs` 公开常量，并在 `design/code.rs`、`prose.rs`（`OctoiiCodeHighlighter`）、`views/files.rs` 与 `views/diff.rs` 四处统一遵守，杜绝超大文件/Diff 卡顿。
7. **`#[derive(Store)]` 适度简化状态结构**：
   - 仅在能明显减少样板代码处采用（如设置页编辑状态或轻量组合态），遵循 KISS/YAGNI，不为用而用。

---

## 6. 分阶段实施路线（4 个可独立提交与验证的 Wave）

> 每完成一个 Wave 必须通过对应编译、Clippy（`-D warnings`）与单元测试后再做一次干净本地提交（**不要 push 到远端**）。

### Wave A：专用 Live 订阅流 + 纯持久 `ReactiveStore` + 演进 `CardRef`
- **涉及文件**：
  - `crates/octoii-core/src/stream.rs`（`LiveSnapshot`、`TerminalTail`、`LiveSubscription`、`subscribe_with_snapshot`、`commit_turn`）
  - `crates/octoii-core/src/view.rs`（`CardRef` 升级为 `:::view{id=...}\n:::` + `octoii-view://` / `octoii-thread://`）
  - `crates/octoii-runtime/src/reactive.rs`（删除 `LiveText` / `LiveProjection` / `durable_revision` / `envelope` / `live`；`ThreadProjection` 保留 `committed_watermark` / `committed_generation`；`bind_thread` 移除 `LiveEventBus`）
  - `crates/octoii-runtime/src/session.rs`（持久提交后通知 `live.commit_turn(...)`）
  - `crates/octoii-runtime/src/ipc.rs`、`ipc/client.rs`、`facade.rs`（`Event::LiveSnapshot`、按需 `WatchThread`、`subscribe_live -> Result<LiveSubscription>`）
  - `crates/octoii-daemon/src/ipc.rs`（`Watch::Thread` 先发 `LiveSnapshot` 再推 `sequence > snapshot.sequence` 增量）
  - `apps/octoii-cli/src/main.rs`（适配 `LiveSubscription`）
  - `crates/octoii-ui/src/bridge.rs`、`thread/{live,mod,message}.rs`、`views/terminal.rs`（删除 `Bridge.live`，接入 `ThreadLiveHub`）
- **专项测试**：
  - `octoii-core::stream`: 晚加入订阅拿到完整 `LiveSnapshot` 且与后续增量无缝衔接（零漏帧、零重复）；`commit_turn` 清空已提交代次缓冲。
  - `octoii-runtime::reactive`: `ReactiveStore` 在流式 token 期间**零唤醒**；持久 `AssistantTurn` 提交更新 `committed_generation`/`committed_watermark`。
  - `octoii-daemon::ipc`: 模拟 turn 进行到一半时新客户端连接 `WatchThread`，验证收到 `LiveSnapshot` + 后续增量无断点。

### Wave B：升级 Octara `0.0.5` + 响应式 `ThemePatch` + 原生 `SystemPreferences` + 清零 198 处动态闭包
- **涉及文件**：
  - `Cargo.toml`、`crates/octoii-ui/Cargo.toml`、`apps/octoii-desktop/Cargo.toml`、`AGENTS.md`
  - `crates/octoii-ui/src/{lib,theme}.rs`、`shell/{mod,state}.rs`、`design/{surface,controls,code}.rs` 及全部 26 个使用 `app.color`/`themed_color`/`themed_control`/`mix` 的 UI 文件
  - `apps/octoii-desktop/src/macos/platform.rs`、`apps/octoii-desktop/src/ui_tests.rs`
- **验收标准**：
  - `git grep -E "app\.color\(|themed_color\(|themed_control\(|app\.code_family\(|app\.control_motion\(" crates/octoii-ui/` 返回 **0 处匹配**；
  - `PlatformBridge` 不再包含 `system_theme` / `system_reduce_motion` / `close_window`；
  - 1 秒 `"System appearance"` 轮询任务彻底移除；
  - 测试中调用 `driver.app_mut().set_system_preferences(...)` 热切换亮/暗色，全树（含 `octara-kit` 按钮/菜单与自定义面板）实时生效。

### Wave C：`octara-markdown 0.0.5` 全局 SPI + 无锁 `TextStreamSink` + Inline-First 线程交互重塑
- **涉及文件**：
  - `crates/octoii-ui/src/syntax.rs`（统一 `HIGHLIGHT_BYTE_LIMIT`，语义 `ColorToken` 高亮）
  - `crates/octoii-ui/src/prose.rs`（全局 `MarkdownRenderer` / `BlockSlotRenderer` / `CodeHighlighter`、`math: true`、`TextRecognizer::file_paths`、`LinkPillContent`）
  - `crates/octoii-ui/src/thread/{live,mod,message,cards,work}.rs`（`TextStreamSink` + `markdown_stream` + `StreamingPacer` + `StreamingEffects::Fade`；删除字符串切分；实现行内可展开 `:::view` 卡片、行内可展开 `turn-change-summary`、内联 Quick-Peek）
  - `crates/octoii-ui/src/views/{diff,files,surface,artifact,terminal,browser}.rs`（抽离可被行内卡片复用的纯内容组件 + 统一 64 KiB 语法高亮上限）
- **验收标准**：
  - `thread/cards.rs` 不再存在原始字符串分割或 `reference_context`；
  - 流式输出包含 `:::view{id=...}\n:::`、`$E=mc^2$`、`src/lib.rs:42`、`[title](octoii-view://...)` 均实时无闪烁渲染；
  - 单击 `:::view` 卡片与 `turn-change-summary` 在对话流内展开预览而不强开右侧面板；点击 `Open in panel ↗` 可无损提升到右侧面板。

### Wave D：`MarkdownComposer` + 组件收口 + 全量验证与视觉回归
- **涉及文件**：
  - `crates/octoii-ui/src/composer/{mod,attachments,controls}.rs`
  - `crates/octoii-ui/src/{panel/mod,details,palette,sidebar/mod,approval/dock,settings/appearance}.rs`
  - `apps/octoii-desktop/src/ui_tests.rs`（更新并新增内联展开、`MarkdownComposer` 光标补全、LaTeX、热切主题等端到端测试与截图用例）
- **最终验收门禁（全部必须绿灯）**：
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  cargo check -p octoii-edge --target wasm32-unknown-unknown
  cargo check -p octoii-runtime --target aarch64-apple-ios --lib
  OCTOII_CAPTURE_DIR=/tmp/octoii-v2-005 cargo test -p octoii-desktop --lib capture_v2_screens -- --ignored --nocapture
  ```
- **必检视觉截图（人工/自动逐张审阅）**：
  1. New thread (Dark)
  2. Thread + DetailsFloat + **行内展开的 `:::view` Diff/Surface 卡片 + LaTeX 公式** (Dark)
  3. Thread + **行内展开的 `turn-change-summary`** (Dark)
  4. Ask / Approval dock (Dark)
  5. Settings / Appearance (Dark)
  6. Mobile compact (Dark)
  7. Thread (Light — 通过 `SystemPreferences` 驱动)
  8. Right Panel Changes (Dark — 点击 `Open in panel ↗` 后)
  9. **Composer 光标锚定 `@` 补全浮层 + 原子 Pill** (Dark)
  10. Model Picker (Dark)
