//! Real Apple Silicon Metal Storybook v6 for Octoii's Thread Stream:
//! - Page 1 (`timeline`): Plan B calm chronological timeline (zero static arrows),
//!   perceptually balanced Dark/Light StepInlineDiff with intra-line token highlights,
//!   inline pills, external link, footnote, Liquid Glass `[ Cite  Copy ]`, code block, hover footer.
//! - Page 2 (`directives`): `:::view` Generative UI with real Metal GPU area sparkline + interactive
//!   controls, compact shrink-fit `:::page` chips (settled + live shimmer), de-boxed airy
//!   `:::callout`, and `:::details`.
//! - Page 3 (`typography`): auto-collapsed long prompt, full H1–H4 hierarchy, feathered `---`,
//!   open de-boxed `EditorialTable`, `$$` math block, unordered/ordered/task lists, blockquote,
//!   Metal shimmer tail, Liquid Glass `↓ Jump to latest`, and single-row composer dock.
//! - Page 4 (`threads`): De-boxed ghost-card Subagents (transparent at rest, soft card reveal on
//!   hover) and editorial Peer Thread dispatches (2 px leading rule, hover `Split`, Z2 Liquid Glass
//!   `thread_hover_peek`).
//! - Page 5 (`dock`): Unified bottom Action Dock for Thread & Subagent — Command Approval (`1 / 2`)
//!   docked above Composer, and `Ask` Question card cleanly replacing the Composer slot.
//! - Page 6 (`security`): Multi-action `BatchApprovalDock` plus independent host-owned Z2 Metal
//!   Liquid Glass `SecuritySurfaceCard` (biometric Touch ID & `request_secret`).

#[cfg(target_os = "macos")]
fn main() {
    octoii_desktop::register_native_gpu_passes();
    macos::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("stream_storybook requires macOS Metal");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{env, fs, path::PathBuf, time::Duration};

    use octara::prelude::*;
    use octara_host_native::{LaunchCapture, ShellConfig, run_app_with_config};
    use octoii_ui::{
        design::{
            action_dock::{
                AskOption, AskQuestionDock, BatchActionItem, BatchApprovalDock,
                CommandApprovalDock, SecuritySurfaceCard,
            },
            delegation::{
                PeerThreadCard, PeerThreadRelation, SubagentGroupTray, SubagentWorker,
                thread_hover_peek, thread_migration_notice,
            },
            gpu::sparkline_area_chart,
            primitives::ActionButton,
            sidebar::{
                DeviceKind, HostEntry, HostHealth, HostsPopoverCard, SidebarFooterBar,
                SidebarHeader, SidebarNavRow, SidebarThreadRow, SidebarThreadState,
                SidebarWorkspaceHeader, WorkspaceIcon,
            },
            stream::mono_meta,
            surfaces::PaneFrame,
            transcript::{
                CalloutTone, CodeBlockSurface, CollapsibleUserBubble, EditorialTable,
                GenerativeViewCard, InlineCallout, InlineDetails, InlineLinkKind, StepDiffLine,
                StepInlineDiff, TableAlign, TableColumn, TimelineMilestone, WorkingShimmerLine,
                artifact_document_chip, assistant_turn_footer, external_link, footnote_pill,
                inline_link_pill, jump_to_latest_pill, liquid_glass_selection_bar, math_block,
                thematic_break,
            },
        },
        theme::native_theme,
    };

    pub fn run() {
        let mut args = env::args().skip(1);
        let page = args.next().unwrap_or_else(|| "timeline".into());
        let mode = args.next().unwrap_or_else(|| "dark".into());
        let out_path = PathBuf::from(
            args.next()
                .unwrap_or_else(|| format!("/tmp/octoii-stream-storybook/{page}-{mode}.png")),
        );
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).expect("create output directory");
        }
        let scheme = match mode.as_str() {
            "light" => ColorScheme::Light,
            _ => ColorScheme::Dark,
        };
        let theme = native_theme(scheme);
        let surface_color = theme.get(ColorToken::Surface);
        let hover_color = theme.get(ColorToken::SurfaceHover);
        let elevated_color = theme.get(ColorToken::SurfaceElevated);
        let accent_color = theme.get(ColorToken::Accent);

        let height = match page.as_str() {
            "typography" => 980.0,
            "threads" => 880.0,
            "dock" => 920.0,
            "security" => 920.0,
            "directives" => 840.0,
            "sidebar" => 820.0,
            _ => 860.0,
        };
        let mut window = WindowOptions {
            presentation: WindowPresentation {
                title: format!("Octoii Stream Storybook · {page} · {mode}").into(),
                theme,
                ..WindowPresentation::default()
            },
            ..WindowOptions::default()
        };
        window.viewport.size = Size::new(820.0, height);

        let page_name = page.clone();
        let app = AppDefinition::new().window(WindowDefinition::new(window, move |_| {
            let content = match page_name.as_str() {
                "directives" => page_directives(elevated_color, accent_color, scheme),
                "typography" => page_typography_and_live(surface_color),
                "threads" => page_subagents_and_threads(surface_color),
                "dock" => page_action_dock(),
                "security" => page_batch_and_security(),
                "sidebar" => page_sidebar(hover_color, accent_color),
                _ => page_chronological_timeline(),
            };
            shell_frame(&page_name, scheme, content)
        }));

        let config = ShellConfig {
            capture: Some(LaunchCapture {
                path: out_path,
                after: Duration::from_millis(250),
            }),
            exit_after_frames: Some(1),
            ..ShellConfig::default()
        };
        run_app_with_config(app, config).expect("run Stream Storybook");
    }

    fn shell_frame(page: &str, scheme: ColorScheme, content: El) -> El {
        let title = match page {
            "directives" => "02 / Directives (:::view GPU Chart, :::page, :::callout, :::details)",
            "typography" => {
                "03 / Full CommonMark (H1–H4, Open Table, Math, ---, Lists) & Live Shimmer"
            }
            "threads" => "04 / Ghost-Card Subagents & Editorial Peer Threads (Zero Box at Rest)",
            "dock" => "05 / Unified Action Dock (Approval above Composer + Ask Replacing Composer)",
            "security" => "06 / Batch Approval & Host-Owned Octoii Security (Liquid Glass)",
            "sidebar" => {
                "07 / Multi-Host Sidebar (Workspace Grouping, Zero Idle Clutter, Liquid Glass Hosts)"
            }
            _ => "01 / Plan B Quiet Timeline, Balanced Word-Diff & Compact Prose",
        };
        let badge = match scheme {
            ColorScheme::Dark => "Metal · Compact 13px · Dark",
            ColorScheme::Light => "Metal · Compact 13px · Light",
        };
        col()
            .size(rel(1.0))
            .p(14.0)
            .gap(10.0)
            .bg(ColorToken::Background)
            .child(
                row()
                    .w(rel(1.0))
                    .px(4.0)
                    .align(AlignItems::Center)
                    .justify(JustifyContent::SpaceBetween)
                    .child(
                        text(title)
                            .text_xs()
                            .text_weight(600)
                            .text_color(ColorToken::TextMuted),
                    )
                    .child(mono_meta(badge)),
            )
            .child(
                PaneFrame::new().padding_steps(0.0).child(
                    col()
                        .size(rel(1.0))
                        .align(AlignItems::Center)
                        .px(20.0)
                        .py(18.0)
                        .child(col().w(rel(1.0)).max_w(720.0).grow(1.0).child(content)),
                ),
            )
    }

    fn page_chronological_timeline() -> El {
        let user_prompt = row().w(rel(1.0)).justify(JustifyContent::End).child(
            CollapsibleUserBubble::new(prose_body(
                "Soften the Dark L1/L2 contrast step so Markdown doesn't look boxy, balance the Dark/Light diff colors, and remove static arrows.",
            )),
        );

        let step_1_diff = StepInlineDiff::new(
            "rust",
            vec![
                StepDiffLine::context(315, "ColorScheme::Dark => theme"),
                StepDiffLine::removed(316, "    .color(ColorToken::Surface, rgb(0x161618))")
                    .with_highlight("0x161618"),
                StepDiffLine::added(316, "    .color(ColorToken::Surface, rgb(0x18181A))")
                    .with_highlight("0x18181A"),
                StepDiffLine::removed(
                    317,
                    "    .color(ColorToken::SurfaceElevated, rgb(0x202022))",
                )
                .with_highlight("0x202022"),
                StepDiffLine::added(
                    317,
                    "    .color(ColorToken::SurfaceElevated, rgb(0x1E1E21))",
                )
                .with_highlight("0x1E1E21"),
                StepDiffLine::context(318, "    .color(ColorToken::SurfaceHover, rgb(0x27272B))"),
                StepDiffLine::removed(
                    319,
                    "    .color(ColorToken::SurfaceSelected, rgb(0x333336))",
                )
                .with_highlight("0x333336"),
                StepDiffLine::added(
                    319,
                    "    .color(ColorToken::SurfaceSelected, rgb(0x313135))",
                )
                .with_highlight("0x313135"),
            ],
        )
        .truncated_more(12);

        let timeline = col()
            .w(rel(1.0))
            .gap(2.0)
            .child(TimelineMilestone::explored("Thought 3s · Explored 4 files"))
            .child(
                TimelineMilestone::edited("crates/octoii-ui-core/src/theme.rs", 14, 4)
                    .expanded(true)
                    .body(step_1_diff),
            )
            .child(TimelineMilestone::command_retried(
                "cargo test -p octoii-ui-core",
                "1 failed",
            ))
            .child(TimelineMilestone::edited(
                "crates/octoii-ui-core/src/theme.rs",
                4,
                2,
            ))
            .child(TimelineMilestone::command(
                "cargo test -p octoii-ui-core",
                "22 passed · 1.1s",
            ));

        let assistant_prose = col()
            .position(Position::Relative)
            .w(rel(1.0))
            .gap(10.0)
            .child(h2("Balanced dark elevation & token-level diffs"))
            .child(
                row()
                    .w(rel(1.0))
                    .gap(6.0)
                    .align(AlignItems::Center)
                    .child(prose_body("Tightened"))
                    .child(inline_link_pill(InlineLinkKind::File, "theme.rs:316"))
                    .child(prose_body("per"))
                    .child(external_link("Apple HIG"))
                    .child(footnote_pill(1))
                    .child(prose_body("and verified"))
                    .child(inline_link_pill(InlineLinkKind::View, "Contrast report"))
                    .child(prose_body("in"))
                    .child(inline_link_pill(InlineLinkKind::Thread, "GPU audit")),
            )
            .child(
                col()
                    .position(Position::Relative)
                    .w(rel(1.0))
                    .pt(36.0)
                    .child(
                        row()
                            .w(rel(1.0))
                            .child(prose_body(
                                "Floating overlays use native Dual-Kawase blur ",
                            ))
                            .child(
                                text("with analytic top-left specular bevels")
                                    .px(4.0)
                                    .rounded(2.0)
                                    .bg(ColorToken::Selection)
                                    .text_size(13.0)
                                    .line_height(LineHeight::Relative(1.55))
                                    .text_color(ColorToken::Text),
                            )
                            .child(prose_body(" and zero 1 px borders.")),
                    )
                    .child(
                        el().position(Position::Absolute)
                            .top(0.0)
                            .left(286.0)
                            .child(liquid_glass_selection_bar(None, None)),
                    ),
            )
            .child(
                CodeBlockSurface::new(
                    "rust",
                    "pub fn apply_liquid_glass_overlay(el: El) -> El {\n    el.light(|s| s.bg(ColorToken::Surface.alpha(0.68)))\n      .dark(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.58)))\n      .backdrop_filter(liquid_glass_overlay_filter())\n}",
                )
                .preview_hovered(true),
            )
            .child(assistant_turn_footer(
                false,
                true,
                Some("claude-opus-4 · 3.2s"),
            ));

        col()
            .w(rel(1.0))
            .gap(16.0)
            .child(user_prompt)
            .child(timeline)
            .child(assistant_prose)
    }

    fn page_directives(elevated_color: Color, accent_color: Color, scheme: ColorScheme) -> El {
        let spark_fill = match scheme {
            ColorScheme::Dark => 0.22,
            ColorScheme::Light => 0.18,
        };

        // 1. :::view{id="..."} Inline Generative UI with real Metal GPU area sparkline + interactive decision controls
        let view_card = GenerativeViewCard::new(
            col()
                .w(rel(1.0))
                .gap(12.0)
                .child(
                    row()
                        .w(rel(1.0))
                        .align(AlignItems::Baseline)
                        .justify(JustifyContent::SpaceBetween)
                        .child(
                            col()
                                .gap(2.0)
                                .child(
                                    text("Metal Frame Budget · 120 Hz ProMotion")
                                        .text_size(13.5)
                                        .text_weight(600)
                                        .text_color(ColorToken::Text),
                                )
                                .child(mono_meta("octara.scene/1 · 2,400 frames · 0 empty")),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .align(AlignItems::Baseline)
                                .pr(28.0)
                                .child(
                                    text("2.1 ms")
                                        .text_size(18.0)
                                        .text_weight(650)
                                        .tabular_nums(true)
                                        .text_color(ColorToken::Text),
                                )
                                .child(mono_meta("p95").text_color(ColorToken::TextSubtle)),
                        ),
                )
                .child(sparkline_area_chart(accent_color, spark_fill))
                .child(
                    row()
                        .w(rel(1.0))
                        .gap(10.0)
                        .child(kpi_tile("Retained Hit", "99.4%", "cached instances"))
                        .child(kpi_tile("Shader Archive", "0.0 ms", "binary warm"))
                        .child(kpi_tile("UI Suite", "68 / 68", "pixel-exact")),
                )
                .child(
                    row()
                        .w(rel(1.0))
                        .pt(2.0)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::SpaceBetween)
                        .child(
                            text("Adopt Compact 13 px + Plan B timeline as default?")
                                .text_xs()
                                .text_color(ColorToken::TextMuted),
                        )
                        .child(
                            row()
                                .gap(8.0)
                                .align(AlignItems::Center)
                                .child(ActionButton::subtle("Keep draft"))
                                .child(ActionButton::primary("Apply to Thread")),
                        ),
                ),
        )
        .preview_hovered(true);

        // 2. :::page compact shrink-fit chips (zero full-width box, zero static ↗, live Metal shimmer!)
        let page_chips = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                ":::page — Compact Shrink-Fit Chips (Settled + Live Shimmer)",
            ))
            .child(
                row()
                    .w(rel(1.0))
                    .gap(8.0)
                    .child(artifact_document_chip(
                        "Octoii v4 Sync Spec",
                        "6 sections · v3",
                        None,
                        None,
                    ))
                    .child(artifact_document_chip(
                        "Metal Material Guide",
                        "updating v4…",
                        Some(elevated_color),
                        Some(0.45),
                    )),
            );

        // 3. Airy de-boxed :::callout (zero heavy slab)
        let callouts = col()
            .w(rel(1.0))
            .gap(6.0)
            .child(section_label(":::callout — De-Boxed Airy Veil (Zero Heavy Slab)"))
            .child(
                InlineCallout::new(
                    CalloutTone::Note,
                    "Internal :::view and :::page directives strip cleanly on Copy so clipboard text stays pure Markdown.",
                )
                .title("Clipboard hygiene"),
            )
            .child(InlineCallout::new(
                CalloutTone::Tip,
                "Click a compact page chip to open the 65% / 35% co-creation split while keeping scroll anchored.",
            ))
            .child(InlineCallout::new(
                CalloutTone::Warning,
                "Credential reveals stay in HighSensitivity scope and require host biometric approval.",
            ));

        // 4. :::details (pure 16 px indent, zero rail)
        let details = col()
            .w(rel(1.0))
            .gap(4.0)
            .child(section_label(":::details — Pure Indentation"))
            .child(InlineDetails::new(
                "SimCluster deterministic seed & invariant checks (4 items)",
            ))
            .child(
                InlineDetails::new("Metal pipeline binary archive cache layout")
                    .expanded(true)
                    .body(
                        text("Compiled MSL libraries are keyed by shader source hash and pixel format, then stored in Octara's binary archive so launches skip runtime compilation.")
                            .text_size(12.5)
                            .line_height(LineHeight::Relative(1.50))
                            .text_color(ColorToken::TextMuted),
                    ),
            );

        col()
            .w(rel(1.0))
            .gap(16.0)
            .child(
                col()
                    .w(rel(1.0))
                    .gap(6.0)
                    .child(section_label(
                        ":::view — Inline Generative UI (GPU Sparkline + Stream Controls)",
                    ))
                    .child(view_card),
            )
            .child(page_chips)
            .child(callouts)
            .child(details)
    }

    fn page_subagents_and_threads(surface_color: Color) -> El {
        // Section 1: De-boxed Ghost-Card Subagents (transparent at rest, soft card reveal on hover)
        let standalone_subagent = SubagentWorker::settled(
            "Verify Siphon watermark lease invariants",
            "done · 9s",
            "Confirmed 0 drift across 128 SimCluster reconnect seeds; no legacy fallback paths remain.",
        )
        .diff_stat(14, 6);

        let parallel_tray = SubagentGroupTray::new(
            "3 subagents",
            "1 running · 1 needs you · 1 done",
        )
        .worker(
            SubagentWorker::running(
                "IPC peer UID lease audit",
                "running · 12s",
                "Reading crates/octoii-daemon/src/uds.rs…",
                surface_color,
            )
            .static_shimmer_phase(0.46),
        )
        .worker(SubagentWorker::needs_you(
            "Database migration verification",
            "needs you",
            "Waiting for command approval in Action Dock below",
        ))
        .worker(
            SubagentWorker::settled(
                "Theme token & shadow calibration",
                "done · 18s",
                "Tightened Dark L1/L2 step to +6 (#18181A / #1E1E21); all 68 UI tests green.",
            )
            .diff_stat(42, 18)
            .preview_hovered(true),
        );

        let subagent_section = col()
            .w(rel(1.0))
            .gap(6.0)
            .child(section_label(
                "SUBAGENTS — ZERO-BOX AT REST, GHOST CARD ON HOVER (LAST ROW HOVERED)",
            ))
            .child(standalone_subagent)
            .child(parallel_tray);

        // Section 2: De-boxed Peer Threads (editorial 2 px rule at rest, ghost card + Split on hover)
        let peer_threads = col()
            .w(rel(1.0))
            .gap(4.0)
            .child(section_label(
                "PEER THREADS — EDITORIAL DISPATCH (FIRST ROW HOVERED FOR GHOST CARD + SPLIT)",
            ))
            .child(
                PeerThreadCard::new(
                    PeerThreadRelation::SentTo,
                    "Review the Overall Architecture",
                    "octara · main",
                    "Requesting Metal BackdropFilter tint separation and zero-halo MSL shader pass for Octoii v4 stream.",
                )
                .attachment("octara-0.1.10-spec.md")
                .timestamp("4m ago")
                .preview_hovered(true),
            )
            .child(
                PeerThreadCard::new(
                    PeerThreadRelation::ReplyFrom,
                    "Review the Overall Architecture",
                    "octara · main",
                    "Published octara 0.1.10 (203daa1) with ShaderArtifact::Metal support and Dual-Kawase specular bevels.",
                )
                .timestamp("2m ago"),
            )
            .child(
                PeerThreadCard::new(
                    PeerThreadRelation::MergedBack,
                    "Dark charcoal ramp experiment",
                    "worktree: ui-dark",
                    "Adopted calibrated +6 Dark L1/L2 surface ramp and stripped Z1 slab shadows across transcript blocks.",
                )
                .diff_stat(18, 9)
                .timestamp("1m ago"),
            )
            .child(thread_migration_notice(
                "Moved to Mac-Studio.local",
                "worktree: fix-sync · source retained",
            ));

        // Section 3: Inline thread:// pill in prose + Z2 Floating Liquid Glass Hover Peek
        let inline_peek_section = col()
            .w(rel(1.0))
            .gap(6.0)
            .child(section_label(
                "INLINE thread:// PILL + Z2 LIQUID GLASS HOVER PEEK",
            ))
            .child(
                col()
                    .position(Position::Relative)
                    .w(rel(1.0))
                    .pt(108.0)
                    .child(
                        row()
                            .w(rel(1.0))
                            .gap(6.0)
                            .align(AlignItems::Center)
                            .child(prose_body("Follow-up GPU benchmarks live in"))
                            .child(inline_link_pill(
                                InlineLinkKind::Thread,
                                "Review the Overall Architecture",
                            ))
                            .child(prose_body("— click to switch or Cmd-click to split.")),
                    )
                    .child(
                        el().position(Position::Absolute)
                            .top(0.0)
                            .left(182.0)
                            .child(thread_hover_peek(
                                "Review the Overall Architecture",
                                "octara · main",
                                "idle · 2m ago",
                                "Published octara 0.1.10 with direct Metal shader support and verified 2.1 ms p95 frame time.",
                            )),
                    ),
            );

        col()
            .w(rel(1.0))
            .gap(16.0)
            .child(subagent_section)
            .child(peer_threads)
            .child(inline_peek_section)
    }

    fn page_action_dock() -> El {
        // Scenario A: Subagent & Thread unified Command Approval docked 8 px above Composer
        let approval_scenario = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                "A. ROUTINE / SUBAGENT APPROVAL — DOCKED 8 PX ABOVE COMPOSER (QUEUE 1 / 2)",
            ))
            .child(
                col()
                    .w(rel(1.0))
                    .gap(2.0)
                    .opacity(0.68)
                    .child(TimelineMilestone::edited(
                        "migrations/20261201_sync_watermark.sql",
                        28,
                        0,
                    ))
                    .child(SubagentWorker::needs_you(
                        "Database migration verification",
                        "needs you",
                        "Waiting for command approval in Action Dock below",
                    )),
            )
            .child(
                CommandApprovalDock::new(
                    "Run database migration",
                    "pnpm db:migrate --env staging --dry-run=false",
                )
                .subagent_origin("Database migration verification · staging")
                .reason(
                    "Applies 1 new SQL migration to staging Postgres and verifies index creation.",
                )
                .queue(1, 2),
            )
            .child(composer_strip("Tell agent what to do instead…"));

        // Scenario B: thread.ask Question Card cleanly replacing the Composer slot
        let ask_scenario = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                "B. ASK QUESTION CARD — CLEANLY REPLACES COMPOSER UNTIL ANSWERED (QUEUE 2 / 2)",
            ))
            .child(
                AskQuestionDock::new("How should concurrent subagent approvals queue in the bottom dock?")
                    .subagent_origin("Architecture planner")
                    .queue(2, 2)
                    .option(
                        AskOption::new("Unified single-slot Action Dock with 1 / N pager")
                            .description("Keeps transcript unobstructed; cycles smoothly to the next request on Allow/Submit.")
                            .selected(true),
                    )
                    .option(
                        AskOption::new("Inline inside each subagent row")
                            .description("Actions scroll away with transcript and duplicate controls across concurrent workers."),
                    )
                    .option(
                        AskOption::new("Stacked floating cards above composer")
                            .description("Shows all pending requests simultaneously but consumes vertical reading space."),
                    ),
            )
            .child(statusline_strip());

        col()
            .w(rel(1.0))
            .gap(18.0)
            .child(approval_scenario)
            .child(thematic_break())
            .child(ask_scenario)
    }

    fn page_batch_and_security() -> El {
        let batch = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                "C. BATCH APPROVAL — COMPACT MULTI-ACTION DOCK ABOVE COMPOSER",
            ))
            .child(
                BatchApprovalDock::new(
                    "3 actions requested",
                    vec![
                        BatchActionItem::new("cargo test -p octoii-ui-core", "workspace"),
                        BatchActionItem::new("git push origin ui", "git remote"),
                        BatchActionItem::new(
                            "ssh deploy@staging-01 systemctl status octoii",
                            "ext-ssh",
                        ),
                    ],
                )
                .subagent_origin("Release verification worker"),
            );

        let biometric = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                "D1. OCTOII SECURITY — HOST-OWNED Z2 LIQUID GLASS (BIOMETRIC APPROVAL)",
            ))
            .child(SecuritySurfaceCard::biometric(
                "Approve protected remote execution",
                "HighSensitivity · Touch ID",
                vec![
                    ("Scope", "octoii/exec/v1 · Mac-Studio.local"),
                    ("Command", "octoii-deploy --release --sign-receipt"),
                    ("Lease", "Verified local workspace + signed hash 9f3c2a"),
                ],
                "Confirm with Touch ID",
            ));

        let secret_req = col()
            .w(rel(1.0))
            .gap(8.0)
            .child(section_label(
                "D2. OCTOII SECURITY — PRIVATE SECRET REQUEST (REDACTED<T>, ZERO LEAK)",
            ))
            .child(SecuritySurfaceCard::secret_request(
                "Provide Anthropic production API key",
                "HighSensitivity · request_secret",
                vec![
                    (
                        "Destination",
                        "octoii-daemon secure keychain (never logged)",
                    ),
                    ("Requested by", "Provider setup · current thread"),
                ],
                "ANTHROPIC_API_KEY",
                "Store Secret",
            ));

        col()
            .w(rel(1.0))
            .gap(16.0)
            .child(batch)
            .child(biometric)
            .child(secret_req)
    }

    fn composer_strip(placeholder: &'static str) -> El {
        col()
            .w(rel(1.0))
            .gap(6.0)
            .child(
                row()
                    .w(rel(1.0))
                    .h(40.0)
                    .px(12.0)
                    .gap(10.0)
                    .align(AlignItems::Center)
                    .rounded(12.0)
                    .border(0.0)
                    .bg(ColorToken::SurfaceElevated)
                    .child(
                        text("+")
                            .text_sm()
                            .text_weight(500)
                            .text_color(ColorToken::TextMuted),
                    )
                    .child(
                        text(placeholder)
                            .grow(1.0)
                            .text_size(13.0)
                            .text_color(ColorToken::TextSubtle),
                    )
                    .child(
                        row()
                            .size(24.0)
                            .rounded(Radius::Full)
                            .align(AlignItems::Center)
                            .justify(JustifyContent::Center)
                            .bg(ColorToken::Accent)
                            .child(
                                text("↑")
                                    .text_xs()
                                    .text_weight(700)
                                    .text_color(ColorToken::AccentText),
                            ),
                    ),
            )
            .child(statusline_strip())
    }

    fn statusline_strip() -> El {
        row()
            .w(rel(1.0))
            .px(4.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::SpaceBetween)
            .child(mono_meta("ui · +18 −6"))
            .child(mono_meta("claude-opus-4 · high · 14% · default"))
    }

    fn page_typography_and_live(surface_color: Color) -> El {
        let long_user_prompt = row().w(rel(1.0)).justify(JustifyContent::End).child(
            CollapsibleUserBubble::new(prose_body(
                "Please audit our sync watermarks and compare the three peer lanes before we finalize the M4B specification:\n\
                 1. Verify siphon/sync/v1 control heartbeats stay decoupled from bulk transfers under saturation.\n\
                 2. Check siphon/sync-bulk/v1 credit windowing when two devices reconnect after offline edits.\n\
                 3. Confirm octoii/exec/v1 verifies local workspace registration, live lease, and signed command hash.\n\
                 4. Summarize the invariants in an open editorial table and include the pacing formula.\n\
                 5. Run deterministic SimCluster replay and capture any remaining watermark drift.\n\
                 6. Check whether any legacy shims remain in octoii-client or octoii-daemon.",
            ))
            .collapsed(true)
            .collapsed_max_height(98.0)
            .hidden_lines_hint("Show 6 more lines"),
        );

        let headings = col()
            .w(rel(1.0))
            .gap(4.0)
            .child(
                text("H1 · Octoii v4 Stream Architecture")
                    .text_size(18.0)
                    .text_weight(650)
                    .line_height(LineHeight::Relative(1.25))
                    .text_color(ColorToken::Text),
            )
            .child(prose_body(
                "Compact 13 px / 1.55 reading density pairs with open de-boxed tables, feathered rules, and whisper-quiet Metal slab highlights.",
            ))
            .child(h2("H2 · Transport Lanes & Durability"))
            .child(
                text("H3 · Credit-Bound Bulk Transfer Guarantees")
                    .pt(6.0)
                    .text_size(14.0)
                    .text_weight(600)
                    .line_height(LineHeight::Relative(1.30))
                    .text_color(ColorToken::Text),
            )
            .child(
                text("H4 · WATERMARK CHECKPOINT INVARIANTS")
                    .pt(4.0)
                    .text_size(11.0)
                    .text_weight(600)
                    .text_color(ColorToken::TextSubtle),
            );

        // Open, de-boxed editorial table directly on L1 Surface!
        let table = EditorialTable::new(
            vec![
                TableColumn {
                    title: "LANE",
                    width: Some(168.0),
                    mono: true,
                    align: TableAlign::Left,
                },
                TableColumn {
                    title: "PURPOSE",
                    width: None,
                    mono: false,
                    align: TableAlign::Left,
                },
                TableColumn {
                    title: "P95 RTT",
                    width: Some(80.0),
                    mono: true,
                    align: TableAlign::Right,
                },
                TableColumn {
                    title: "QUOTA",
                    width: Some(92.0),
                    mono: true,
                    align: TableAlign::Right,
                },
            ],
            vec![
                vec![
                    "siphon/sync/v1".into(),
                    "Control frames & canonical watermarks".into(),
                    "1.4 ms".into(),
                    "Unbounded".into(),
                ],
                vec![
                    "siphon/sync-bulk/v1".into(),
                    "Pack streaming & snapshot catch-up".into(),
                    "4.8 ms".into(),
                    "16 MiB".into(),
                ],
                vec![
                    "octoii/exec/v1".into(),
                    "Workspace exec, PTY & signed receipts".into(),
                    "2.1 ms".into(),
                    "Per-lease".into(),
                ],
            ],
        );

        let math = math_block("W_next = min(W_ack + C_credit, B_window)   ·   t_fade = 140 ms");

        // Unordered + Ordered (hanging tabular numbers) + Task checklist
        let lists = row()
            .w(rel(1.0))
            .gap(18.0)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .child(ordered_item(1, "Open borderless tables directly on L1"))
                    .child(ordered_item(2, "Balanced Dark/Light linear diff fills"))
                    .child(ordered_item(3, "Zero static arrows on resting rows")),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .child(task_item(
                        true,
                        "Tighten Dark L1/L2 ramp (#18181A / #1E1E21)",
                    ))
                    .child(task_item(true, "Single-pass Metal sparkline & slab sheen"))
                    .child(task_item(false, "Wire Turn-Top Anchor on Enter submit")),
            );

        let blockquote = row()
            .w(rel(1.0))
            .gap(12.0)
            .py(2.0)
            .child(
                el().w(2.0)
                    .rounded(Radius::Full)
                    .bg(ColorToken::TextSubtle.alpha(0.45))
                    .a11y_hidden(),
            )
            .child(
                text("Keep Siphon directly on the native hot path — never interpose an HTTP bridge between the desktop/mobile client and the resident writer.")
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.5)
                    .line_height(LineHeight::Relative(1.55))
                    .text_color(ColorToken::TextMuted),
            );

        let live_tail = col()
            .w(rel(1.0))
            .gap(4.0)
            .child(TimelineMilestone::explored("Thought 2s · Explored 6 files"))
            .child(
                WorkingShimmerLine::new(
                    "Verifying SimCluster watermark convergence…",
                    surface_color,
                )
                .elapsed("8s · esc to interrupt")
                .static_phase(0.42),
            );

        let composer_dock = col()
            .w(rel(1.0))
            .gap(10.0)
            .align(AlignItems::Center)
            .child(jump_to_latest_pill(None))
            .child(
                col()
                    .w(rel(1.0))
                    .gap(6.0)
                    .child(
                        row()
                            .w(rel(1.0))
                            .h(40.0)
                            .px(12.0)
                            .gap(10.0)
                            .align(AlignItems::Center)
                            .rounded(12.0)
                            .border(0.0)
                            .bg(ColorToken::SurfaceElevated)
                            .child(
                                text("+")
                                    .text_sm()
                                    .text_weight(500)
                                    .text_color(ColorToken::TextMuted),
                            )
                            .child(
                                text("Ask anything…")
                                    .grow(1.0)
                                    .text_size(13.0)
                                    .text_color(ColorToken::TextSubtle),
                            )
                            .child(
                                row()
                                    .size(24.0)
                                    .rounded(Radius::Full)
                                    .align(AlignItems::Center)
                                    .justify(JustifyContent::Center)
                                    .bg(ColorToken::Accent)
                                    .child(
                                        text("↑")
                                            .text_xs()
                                            .text_weight(700)
                                            .text_color(ColorToken::AccentText),
                                    ),
                            ),
                    )
                    .child(
                        row()
                            .w(rel(1.0))
                            .px(4.0)
                            .align(AlignItems::Center)
                            .justify(JustifyContent::SpaceBetween)
                            .child(mono_meta("ui · +18 −6"))
                            .child(mono_meta("claude-opus-4 · high · 14% · default")),
                    ),
            );

        col()
            .w(rel(1.0))
            .grow(1.0)
            .justify(JustifyContent::SpaceBetween)
            .child(
                col()
                    .w(rel(1.0))
                    .gap(10.0)
                    .child(long_user_prompt)
                    .child(headings)
                    .child(table)
                    .child(thematic_break())
                    .child(math)
                    .child(lists)
                    .child(blockquote)
                    .child(live_tail),
            )
            .child(composer_dock)
    }

    fn prose_body(content: &'static str) -> El {
        text(content)
            .text_size(13.0)
            .line_height(LineHeight::Relative(1.55))
            .text_color(ColorToken::Text)
    }

    fn h2(title: &'static str) -> El {
        text(title)
            .pt(10.0)
            .text_size(15.5)
            .text_weight(600)
            .line_height(LineHeight::Relative(1.25))
            .text_color(ColorToken::Text)
    }

    fn section_label(label: &'static str) -> El {
        mono_meta(label).text_color(ColorToken::TextSubtle)
    }

    fn kpi_tile(label: &'static str, value: &'static str, note: &'static str) -> El {
        col()
            .grow(1.0)
            .min_w(0.0)
            .p(10.0)
            .gap(4.0)
            .rounded_lg()
            .bg(ColorToken::Surface)
            .child(text(label).text_xs().text_color(ColorToken::TextMuted))
            .child(
                text(value)
                    .text_size(16.0)
                    .text_weight(650)
                    .tabular_nums(true)
                    .text_color(ColorToken::Text),
            )
            .child(mono_meta(note).text_color(ColorToken::TextSubtle))
    }

    fn ordered_item(n: u32, label: &'static str) -> El {
        row()
            .w(rel(1.0))
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                text(format!("{n}."))
                    .w(16.0)
                    .shrink(0.0)
                    .text_align(TextAlign::Right)
                    .text_family(FontFamilyToken::Mono)
                    .tabular_nums(true)
                    .text_size(11.5)
                    .text_color(ColorToken::TextSubtle)
                    .select_none(),
            )
            .child(
                text(label)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.5)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::Text),
            )
    }

    fn task_item(done: bool, label: &'static str) -> El {
        let box_el = if done {
            row()
                .size(14.0)
                .shrink(0.0)
                .rounded_sm()
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .bg(ColorToken::Accent)
                .child(
                    text("✓")
                        .text_size(10.0)
                        .text_weight(700)
                        .text_color(ColorToken::AccentText),
                )
        } else {
            row()
                .size(14.0)
                .shrink(0.0)
                .rounded_sm()
                .bg(ColorToken::SurfacePressed)
        };
        row()
            .w(rel(1.0))
            .gap(8.0)
            .align(AlignItems::Center)
            .child(box_el)
            .child(
                text(label)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.5)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(if done {
                        ColorToken::TextMuted
                    } else {
                        ColorToken::Text
                    }),
            )
    }

    fn page_sidebar(surface_color: Color, accent_color: Color) -> El {
        let multi_host_sidebar = octoii_ui::design::gpu::apply_liquid_glass_sidebar(
            col()
                .w(260.0)
                .h(680.0)
                .rounded(14.0)
                .border(0.0)
                .overflow_x(Overflow::Hidden)
                .overflow_y(Overflow::Hidden)
                .child(SidebarHeader::new())
                .child(
                    col()
                        .w(rel(1.0))
                        .grow(1.0)
                        .px(6.0)
                        .gap(2.0)
                        .child(SidebarNavRow::needs_you("2"))
                        .child(SidebarNavRow::automations("3"))
                        .child(el().h(12.0))
                        .child(
                            SidebarWorkspaceHeader::emoji("octoii", "🐙")
                                .host_tag("2 hosts")
                                .preview_hovered(true),
                        )
                        .child(
                            SidebarThreadRow::new("Resident daemon UDS + TokioPackReader", "now")
                                .state(SidebarThreadState::Running)
                                .pulse_color(accent_color)
                                .selected(true)
                                .diff_stat(24, 6)
                                .subagents(2, true, surface_color)
                                .static_shimmer_phase(0.35),
                        )
                        .child(
                            SidebarThreadRow::new("Approve LaunchAgent migration", "4m")
                                .state(SidebarThreadState::NeedsYou)
                                .remote_host("vps-sg-01", HostHealth::Online),
                        )
                        .child(
                            SidebarThreadRow::new("Explore compact diff gutter", "18m")
                                .state(SidebarThreadState::Fork)
                                .diff_stat(8, 2),
                        )
                        .child(SidebarThreadRow::new("Wire octoii-tunnel peer sync", "2h"))
                        .child(el().h(12.0))
                        .child(
                            SidebarWorkspaceHeader::new("infra-deploy", ColorToken::Success)
                                .host_tag("vps-sg-01"),
                        )
                        .child(
                            SidebarThreadRow::new("Rotate edge TLS certificates", "12m")
                                .state(SidebarThreadState::Unread)
                                .remote_host("vps-sg-01", HostHealth::Online)
                                .external_harness("Claude"),
                        )
                        .child(
                            SidebarThreadRow::new("Nightly postgres backup check", "1d")
                                .remote_host("home-linux", HostHealth::Offline),
                        )
                        .child(el().h(12.0))
                        .child(SidebarWorkspaceHeader::personal())
                        .child(SidebarThreadRow::new("Q3 architecture notes", "3d")),
                )
                .child(
                    SidebarFooterBar::new("3 hosts · 1 offline", HostHealth::Offline)
                        .grouped(true)
                        .filter_active(false),
                ),
        );

        let hosts_popover = HostsPopoverCard::new(vec![
            HostEntry::new(
                "This Mac",
                "Local",
                "Apple Silicon · native Metal",
                HostHealth::Online,
                2,
            )
            .kind(DeviceKind::Desktop)
            .filtered(true),
            HostEntry::new(
                "vps-sg-01",
                "Tunnel",
                "14ms · Ubuntu 24.04 · 2 workspaces",
                HostHealth::Online,
                1,
            )
            .kind(DeviceKind::Server),
            HostEntry::new(
                "home-linux",
                "SSH",
                "offline · last seen 18m ago",
                HostHealth::Offline,
                0,
            )
            .kind(DeviceKind::Server),
        ])
        .paired_devices(vec![
            HostEntry::new(
                "iPhone 16 Pro",
                "iOS",
                "E2EE · 2s ago · Face ID signer",
                HostHealth::Online,
                0,
            )
            .kind(DeviceKind::Phone),
            HostEntry::new(
                "iPad Pro",
                "iPadOS",
                "E2EE · syncing checkpoints",
                HostHealth::Syncing,
                0,
            )
            .kind(DeviceKind::Tablet),
        ]);

        let flat_sidebar_preview = octoii_ui::design::gpu::apply_liquid_glass_sidebar(
            col()
                .w(292.0)
                .rounded(14.0)
                .border(0.0)
                .overflow_x(Overflow::Hidden)
                .overflow_y(Overflow::Hidden)
                .child(SidebarHeader::new().title_clearance(12.0).search_open(""))
                .child(
                    col()
                        .w(rel(1.0))
                        .px(6.0)
                        .pb(6.0)
                        .gap(2.0)
                        .child(
                            SidebarThreadRow::new("Polish Action Dock glass", "6m")
                                .pinned(true)
                                .preview_hovered(true)
                                .workspace_badge(WorkspaceIcon::Emoji("🐙".into()), "octoii")
                                .diff_stat(14, 3),
                        )
                        .child(
                            SidebarThreadRow::new("Rotate edge TLS certificates", "12m")
                                .state(SidebarThreadState::Unread)
                                .workspace_badge(
                                    WorkspaceIcon::Folder(ColorToken::Success),
                                    "infra-deploy",
                                )
                                .remote_host("vps-sg-01", HostHealth::Online),
                        )
                        .child(
                            SidebarThreadRow::new("Q3 architecture notes", "3d")
                                .workspace_badge(WorkspaceIcon::Personal, "Personal"),
                        ),
                )
                .child(SidebarFooterBar::new("This Mac", HostHealth::Online).grouped(false)),
        );

        row()
            .w(rel(1.0))
            .gap(24.0)
            .align(AlignItems::Start)
            .justify(JustifyContent::Center)
            .child(
                col()
                    .gap(8.0)
                    .child(mono_meta("MULTI-HOST GROUPED (260px)"))
                    .child(multi_host_sidebar),
            )
            .child(
                col()
                    .gap(16.0)
                    .child(
                        col()
                            .gap(8.0)
                            .child(mono_meta("HOSTS POPOVER (Z2 LIQUID GLASS)"))
                            .child(hosts_popover),
                    )
                    .child(
                        col()
                            .gap(8.0)
                            .child(mono_meta("FLAT LIST + WORKSPACE META + SEARCH"))
                            .child(flat_sidebar_preview),
                    ),
            )
    }
}
