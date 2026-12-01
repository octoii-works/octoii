//! Zero-line Glass design system: tokens, motion, 5 scaffolds, and 24 orthogonal components.

// New Step 1 domain-organized design system modules
pub mod feedback;
pub mod inputs;
pub mod menus;
pub mod motion;
pub mod primitives;
pub mod scaffolds;
pub mod stream;
pub mod surfaces;
pub mod tokens;

// Existing shared / legacy modules (legacy callers migrate in Step 2)
pub mod code;
pub mod controls;
pub mod disclosure;
pub mod navigation;
pub mod popups;
pub mod surface;
pub mod workbench;

use octara::prelude::*;

pub type PressHandler = Box<dyn Fn(&mut WriteCx<'_>)>;
pub type ViewBuilder = Box<dyn FnMut(&mut BuildCx<'_>) -> View>;

pub fn keyed_by<K: PartialEq + 'static>(
    name: &'static str,
    mut key: impl FnMut(&mut ReadCx<'_>) -> K + 'static,
    mut build: impl FnMut(&mut BuildCx<'_>, &K) -> El + 'static,
) -> View {
    #[derive(PartialEq)]
    struct Branch<K>(&'static str, K);

    impl<K> std::fmt::Display for Branch<K> {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    keyed(
        move |r| Branch(name, key(r)),
        move |b, branch| build(b, &branch.1),
    )
}

#[cfg(test)]
mod tests {
    use octara::prelude::*;
    use octara_icons as icons;
    use octara_inspect::HeadlessDriver;
    use octara_kit::{Command, CommandPaletteState, DialogState};

    use super::{
        feedback::{
            ConfirmSheet, FeedbackTone, InlineBanner, QuietEmptyState, ToastBanner, Tooltip, keycap,
        },
        inputs::{
            FormRow, FormSection, FramelessInput, InlineStepper, SegmentedPill, ToggleSwitch,
        },
        menus::{ActionMenu, ActionMenuItem, ChoiceItem, ChoiceMenu, CommandPaletteFrame},
        primitives::{ActionButton, GhostTrigger, IconAction, Pill, PillRow},
        scaffolds::{
            DetailScaffold, MobileRouterShell, PaneScaffold, PaneWidthClass, ReadingColumn,
            ReadingWidthContext, RootScaffold, SettingsScaffold, SidebarShell, ToolPaneScaffold,
        },
        stream::{CardDeckIcon, DiffStat, HoverActionSlot, HoverSlotAlign, LinearEntry, mono_meta},
        surfaces::{FloatingSurface, HoverGapHandle, PaneFocus, PaneFrame, ScrollFadeHeader},
        tokens::{PILL_ROW_MARGIN_X, PILL_ROW_PADDING_X, SIDEBAR_INSET},
    };
    use crate::theme::{InterfaceStyle, native_theme};

    fn launch_view(
        width: f32,
        height: f32,
        build: impl FnOnce(&mut BuildCx<'_>) -> El + 'static,
    ) -> (HeadlessDriver, WindowId) {
        let mut window = WindowOptions {
            presentation: WindowPresentation {
                theme: native_theme(ColorScheme::Dark),
                ..WindowPresentation::default()
            },
            ..WindowOptions::default()
        };
        window.viewport.size = Size::new(width, height);
        let app = AppDefinition::new().window(WindowDefinition::new(window, build));
        let mut driver = HeadlessDriver::default();
        let win = driver.launch(app).expect("launch headless window")[0];
        (driver, win)
    }

    #[test]
    fn plumb_line_and_card_deck_invariants_hold() {
        assert_eq!(PILL_ROW_MARGIN_X + PILL_ROW_PADDING_X, SIDEBAR_INSET);
        assert_eq!(CardDeckIcon::new(icons::MESSAGE_SQUARE, 1).peek_count(), 0);
        assert_eq!(CardDeckIcon::new(icons::MESSAGE_SQUARE, 2).peek_count(), 1);
        assert_eq!(CardDeckIcon::new(icons::MESSAGE_SQUARE, 3).peek_count(), 2);
        assert_eq!(CardDeckIcon::new(icons::MESSAGE_SQUARE, 5).peek_count(), 2);

        assert_eq!(PaneWidthClass::from_width(720.0), PaneWidthClass::Wide);
        assert_eq!(PaneWidthClass::Wide.user_bubble_max_ratio(), 0.72);
        assert!(!PaneWidthClass::Wide.compact_statusline());

        assert_eq!(PaneWidthClass::from_width(450.0), PaneWidthClass::Narrow);
        assert_eq!(PaneWidthClass::Narrow.user_bubble_max_ratio(), 0.85);
        assert!(!PaneWidthClass::Narrow.compact_statusline());

        assert_eq!(PaneWidthClass::from_width(380.0), PaneWidthClass::Compact);
        assert_eq!(PaneWidthClass::Compact.user_bubble_max_ratio(), 0.85);
        assert!(PaneWidthClass::Compact.compact_statusline());
    }

    #[test]
    fn choice_menu_search_threshold_matches_spec() {
        let small = (0..6)
            .map(|i| ChoiceItem::new(i.to_string(), format!("Item {i}")))
            .collect::<Vec<_>>();
        let large = (0..7)
            .map(|i| ChoiceItem::new(i.to_string(), format!("Item {i}")))
            .collect::<Vec<_>>();

        let (driver, win) = launch_view(960.0, 640.0, move |b| {
            let sel_a = b.signal(Some("0".to_owned()));
            let sel_b = b.signal(Some("0".to_owned()));
            let menu_small = ChoiceMenu::new(
                "choice-small",
                "Effort",
                |_| GhostTrigger::new("Low").build(),
                small,
                sel_a.into(),
            );
            let menu_large = ChoiceMenu::new(
                "choice-large",
                "Model",
                |_| GhostTrigger::new("Model 0").build(),
                large,
                sel_b.into(),
            );
            assert!(!menu_small.is_searchable());
            assert!(menu_large.is_searchable());
            row().child(menu_small.build(b)).child(menu_large.build(b))
        });
        let tree = driver.app().runtime().window(win).unwrap().tree();
        assert_eq!(tree.theme_at(tree.root()).custom_color_names().count(), 0);
    }

    #[test]
    fn surfaces_primitives_inputs_and_stream_mount_cleanly_in_headless() {
        let (driver, win) = launch_view(1100.0, 760.0, |b| {
            let scroll_y = b.signal(0.0_f32);
            let toggle = b.signal(false);
            let style_mode = b.signal(InterfaceStyle::Glass);
            let text_val = b.signal(String::new());
            let count = b.signal(14_i64);
            let details_open = b.signal(false);
            let dialog_open = b.signal(false);
            let confirm_state = DialogState::new(b, dialog_open);
            let palette_open = b.signal(false);
            let commands = b.list_from([("open".to_owned(), Command::new("Open File"))]);
            let palette_state = CommandPaletteState::new(b, palette_open, commands, |_, _| {});

            let sidebar = SidebarShell::new(
                col()
                    .child(
                        PillRow::new(text("Active thread"))
                            .selected(true)
                            .leading(CardDeckIcon::new(icons::MESSAGE_SQUARE, 3))
                            .trailing(mono_meta("now"))
                            .test_id("test-pill-row"),
                    )
                    .child(
                        PillRow::new(text("Single pane"))
                            .leading(CardDeckIcon::new(icons::TERMINAL, 1))
                            .test_id("test-pill-row-2"),
                    ),
            )
            .top(IconAction::ghost(icons::PLUS, "New thread").test_id("test-icon-ghost"))
            .bottom(IconAction::circle(icons::SETTINGS, "Settings").test_id("test-icon-circle"))
            .test_id("test-sidebar-shell");

            let pane = PaneScaffold::new(
                scroll_y.read_only(),
                ReadingColumn::new(move |b| {
                    let width_ctx = b.context::<ReadingWidthContext>();
                    col()
                        .gap_3()
                        .child(
                            text(bind(move |r| {
                                format!(
                                    "{:?}",
                                    width_ctx
                                        .map(|c| r.get(c.0))
                                        .unwrap_or(PaneWidthClass::Wide)
                                )
                            }))
                            .test_id("test-reading-class"),
                        )
                        .child(Pill::chrome("octoii · ui").test_id("test-pill-chrome"))
                        .child(Pill::inline_link("src/theme.rs:42").test_id("test-pill-link"))
                        .child(
                            GhostTrigger::new("main")
                                .mono()
                                .test_id("test-ghost-trigger"),
                        )
                        .child(ActionButton::primary("Allow").test_id("test-action-primary"))
                        .child(ActionButton::danger("Delete").test_id("test-action-danger"))
                        .child(
                            FormSection::new()
                                .title("Appearance")
                                .row(
                                    FormRow::new(
                                        "Glass panes",
                                        ToggleSwitch::new(toggle.into(), "Glass panes")
                                            .test_id("test-toggle"),
                                    )
                                    .description("Subtle translucency on tiled panes"),
                                )
                                .row(FormRow::new(
                                    "Interface style",
                                    SegmentedPill::new(
                                        "test-segmented",
                                        "Interface style",
                                        style_mode.into(),
                                        [
                                            (InterfaceStyle::Glass, "Glass", "glass"),
                                            (InterfaceStyle::Classic, "Classic", "classic"),
                                        ],
                                    )
                                    .build(b),
                                ))
                                .row(FormRow::new(
                                    "Font size",
                                    InlineStepper::new(count.into(), 8, 32, "Font size")
                                        .suffix(" px")
                                        .test_id("test-stepper"),
                                ))
                                .row(FormRow::new(
                                    "Filter",
                                    FramelessInput::single_line(text_val.into())
                                        .placeholder("Search…")
                                        .test_id("test-input"),
                                )),
                        )
                        .child(
                            LinearEntry::tool("Read(src/theme.rs)")
                                .summary("Read 214 lines")
                                .test_id("test-linear-tool"),
                        )
                        .child(
                            LinearEntry::error("Bash(cargo test)")
                                .summary("2 failed")
                                .test_id("test-linear-error"),
                        )
                        .child(
                            LinearEntry::working("Verifying theme tokens…")
                                .test_id("test-linear-working"),
                        )
                        .child(
                            LinearEntry::subagent("IPC audit · 12s")
                                .test_id("test-linear-subagent"),
                        )
                        .child(
                            LinearEntry::details("Thought for 4s", details_open.into())
                                .expandable(details_open.into(), |_| text("Expanded details"))
                                .test_id("test-linear-details"),
                        )
                        .child(
                            col()
                                .group("msg-turn")
                                .child(text("Assistant reply"))
                                .child(
                                    HoverActionSlot::new(
                                        "msg-turn",
                                        IconAction::ghost(icons::COPY, "Copy"),
                                    )
                                    .align(HoverSlotAlign::Start)
                                    .test_id("test-hover-slot"),
                                ),
                        )
                        .child(DiffStat::new(14, 3).test_id("test-diff-stat"))
                        .child(
                            ToastBanner::new(FeedbackTone::Success, "Copied")
                                .action("Undo", |_| {})
                                .test_id("test-toast"),
                        )
                        .child(
                            InlineBanner::new(FeedbackTone::Warning, "Allow pnpm test?")
                                .actions(ActionButton::primary("Allow"))
                                .test_id("test-inline-banner"),
                        )
                        .child(
                            QuietEmptyState::new("No changes")
                                .icon(icons::FILE_DIFF)
                                .test_id("test-empty-state"),
                        )
                        .child(
                            ActionMenu::new(vec![vec![
                                ActionMenuItem::new("menu-copy", "Copy", |_| {}).shortcut("⌘C"),
                                ActionMenuItem::new("menu-delete", "Delete", |_| {}).danger(),
                            ]])
                            .test_id("test-action-menu"),
                        )
                        .child(Tooltip::new(keycap("⌘K"), "Command palette").shortcut("⌘K"))
                        .child(FloatingSurface::block().child(text("Block surface")))
                        .child(
                            PaneFrame::new()
                                .focus(PaneFocus::Active)
                                .child(text("Inner")),
                        )
                        .child(ScrollFadeHeader::new(scroll_y.read_only()))
                        .child(ConfirmSheet::new(
                            confirm_state,
                            "Delete thread?",
                            "This cannot be undone.",
                            "Delete",
                            |_| {},
                        ))
                        .child(CommandPaletteFrame::new(palette_state))
                })
                .test_id("test-reading-col")
                .build(b),
            )
            .header_leading(Pill::chrome("Design showcase"))
            .test_id("test-pane-scaffold");

            let tool = ToolPaneScaffold::new(text("Changes"), text("Diff body"))
                .test_id("test-tool-pane")
                .build(b);

            row()
                .size(rel(1.0))
                .child(sidebar)
                .child(
                    HoverGapHandle::vertical()
                        .test_id("test-gap-handle")
                        .build(b),
                )
                .child(pane)
                .child(HoverGapHandle::vertical().build(b))
                .child(tool)
        });

        let tree = driver.app().runtime().window(win).unwrap().tree();
        for id in [
            "test-sidebar-shell",
            "test-pill-row",
            "test-pane-scaffold",
            "test-gap-handle",
            "test-tool-pane",
            "test-reading-col",
            "test-pill-chrome",
            "test-pill-link",
            "test-ghost-trigger",
            "test-action-primary",
            "test-toggle",
            "test-stepper",
            "test-input",
            "test-linear-tool",
            "test-linear-error",
            "test-linear-working",
            "test-linear-subagent",
            "test-linear-details",
            "test-hover-slot",
            "test-diff-stat",
            "test-toast",
            "test-inline-banner",
            "test-empty-state",
            "test-action-menu",
        ] {
            assert!(
                !tree.test_ids(id).is_empty(),
                "expected component `{id}` to mount in headless tree"
            );
        }
    }

    #[test]
    fn settings_and_mobile_router_scaffolds_mount_cleanly() {
        let (driver, win) = launch_view(390.0, 844.0, |b| {
            let scroll_y = b.signal(0.0_f32);
            let in_detail = b.signal(false);
            col()
                .size(rel(1.0))
                .child(
                    SettingsScaffold::new(scroll_y.read_only(), text("General"))
                        .section(FormSection::new().title("Interface"))
                        .test_id("test-settings-scaffold"),
                )
                .child(
                    MobileRouterShell::new(
                        in_detail.read_only(),
                        |_| {
                            RootScaffold::new(text("Sessions list"), text("Icons"))
                                .quick_ask(text("Ask anything..."))
                                .test_id("test-mobile-root")
                        },
                        |_| {
                            DetailScaffold::new(text("Thread"), text("Messages"))
                                .pane_switcher(text("Thread | Changes"))
                                .test_id("test-mobile-detail")
                        },
                    )
                    .test_id("test-mobile-router"),
                )
        });
        let tree = driver.app().runtime().window(win).unwrap().tree();
        assert!(!tree.test_ids("test-settings-scaffold").is_empty());
        assert!(!tree.test_ids("test-mobile-router").is_empty());
        assert!(!tree.test_ids("test-mobile-root").is_empty());
    }
}
