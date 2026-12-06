//! Parses choice options and collects an ordinary user reply.

use std::{collections::BTreeSet, rc::Rc};

use octara::prelude::*;
use octara_kit::{button, text_field};

use super::ChoiceStatus;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Single,
    Multi,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct OptionRow {
    id: String,
    label: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Choice {
    mode: Mode,
    title: Option<String>,
    options: Vec<OptionRow>,
}

impl Choice {
    pub(super) fn parse(mode: &str, title: Option<&str>, lines: &str) -> Option<Self> {
        let mode = match mode {
            "single" => Mode::Single,
            "multi" => Mode::Multi,
            _ => return None,
        };
        let mut seen = BTreeSet::new();
        let mut options = Vec::new();
        for line in lines.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (id, label) = line.strip_prefix("- [")?.split_once("] ")?;
            let label = label.trim();
            if id.is_empty()
                || id.contains(['[', ']'])
                || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                || label.is_empty()
                || !seen.insert(id)
            {
                return None;
            }
            options.push(OptionRow {
                id: id.into(),
                label: label.into(),
            });
        }
        (!options.is_empty()).then(|| Self {
            mode,
            title: title
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned),
            options,
        })
    }

    pub(super) fn accepts(&self, ids: &[String]) -> bool {
        !ids.is_empty()
            && (self.mode == Mode::Multi || ids.len() == 1)
            && ids.iter().collect::<BTreeSet<_>>().len() == ids.len()
            && ids
                .iter()
                .all(|id| self.options.iter().any(|row| row.id == *id))
    }

    pub(super) fn view(
        &self,
        b: &mut BuildCx<'_>,
        complete: bool,
        enabled: ReadSignal<bool>,
        status: ReadSignal<ChoiceStatus>,
        send: impl Fn(&mut WriteCx<'_>, Vec<String>, String) -> bool + 'static,
    ) -> El {
        let options: Rc<[OptionRow]> = Rc::from(self.options.clone());
        let summary_options = options.clone();
        let selected = b.signal(BTreeSet::<usize>::new());
        let note = b.signal(String::new());
        let editable = b.memo(move |r| {
            complete
                && r.get(enabled)
                && r.with(status, |status| matches!(status, ChoiceStatus::Open))
        });
        let pending =
            b.memo(move |r| r.with(status, |status| matches!(status, ChoiceStatus::Pending)));
        let mode = self.mode;
        let send = Rc::new(send);
        let controls = show(
            move |r| {
                r.with(status, |status| {
                    !matches!(status, ChoiceStatus::Selected(_))
                })
            },
            move |_| {
                let rows = vstack().spacing(spacing_steps(1.0)).min_width(0);
                if !complete {
                    return rows.children(
                        options
                            .iter()
                            .map(|option| text(option.label.clone()).text_wrap(TextWrap::Words)),
                    );
                }
                let submit = {
                    let options = options.clone();
                    let send = send.clone();
                    Rc::new(move |w: &mut WriteCx<'_>| {
                        if !w.get(editable) {
                            return;
                        }
                        let ids: Vec<_> = w.with(selected, |selected| {
                            selected
                                .iter()
                                .map(|&index| options[index].id.clone())
                                .collect()
                        });
                        if !ids.is_empty() {
                            let note = w.get(note);
                            send(w, ids, note);
                        }
                    })
                };
                let rows = rows.children(options.iter().enumerate().map(|(index, option)| {
                    let checked = move |r: &mut ReadCx<'_>| {
                        r.with(selected, |selected| selected.contains(&index))
                    };
                    let row = button(option.label.clone())
                        .test_id(format!("directive-choice-option-{index}"))
                        .style_label(|style| style.text_wrap(TextWrap::Words))
                        .leading(text("✓").opacity(
                            move |r: &mut ReadCx<'_>| {
                                if checked(r) { 1.0_f32 } else { 0.0 }
                            },
                        ))
                        .selected(checked)
                        .disabled(move |r: &mut ReadCx<'_>| !r.get(editable))
                        .on_tap(move |w| {
                            if !w.get(editable) {
                                return;
                            }
                            match mode {
                                Mode::Single => {
                                    w.set_if_changed(selected, [index].into());
                                }
                                Mode::Multi => {
                                    let mut choices = w.get(selected);
                                    if !choices.insert(index) {
                                        choices.remove(&index);
                                    }
                                    w.set(selected, choices);
                                }
                            }
                        });
                    let row = if mode == Mode::Single {
                        let submit = submit.clone();
                        row.on_double_press(move |w| {
                            if w.get(editable) {
                                w.set_if_changed(selected, [index].into());
                                submit(w);
                            }
                        })
                    } else {
                        row
                    };
                    row.build().fill_width().distribute(Distribute::Start)
                }));
                let submit_note = submit.clone();
                rows.child(
                    hstack()
                        .align(Align::Center)
                        .min_width(0)
                        .spacing(spacing_steps(2.0))
                        .child(
                            text_field(note.into())
                                .label("Optional note")
                                .placeholder("Optional note")
                                .test_id("directive-choice-note")
                                .min_width(0)
                                .grow(1.0)
                                .disabled(move |r: &mut ReadCx<'_>| !r.get(editable))
                                .submit_on_enter()
                                .on_submit(move |w| submit_note(w)),
                        )
                        .child(
                            button("Send choice")
                                .primary()
                                .test_id("directive-choice-send")
                                .loading(pending)
                                .disabled(move |r: &mut ReadCx<'_>| {
                                    !r.get(editable) || r.with(selected, BTreeSet::is_empty)
                                })
                                .on_tap(move |w| submit(w)),
                        ),
                )
            },
        );
        let receipt = show(
            move |r| r.with(status, |status| matches!(status, ChoiceStatus::Selected(_))),
            move |_| {
                let options = summary_options.clone();
                vstack()
                    .min_width(0)
                    .spacing(spacing_steps(1.0))
                    .test_id("directive-choice-selected")
                    .child(
                        text("✓ Selected")
                            .font(Font::Caption)
                            .foreground(ColorToken::Success)
                            .semantic_role(SemanticRole::Status),
                    )
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            r.with(status, |status| match status {
                                ChoiceStatus::Selected(ids) => ids
                                    .iter()
                                    .map(|id| {
                                        options
                                            .iter()
                                            .find(|row| row.id == *id)
                                            .map_or(id.as_str(), |row| row.label.as_str())
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                _ => String::new(),
                            })
                        })
                        .text_wrap(TextWrap::Words),
                    )
            },
        );
        vstack()
            .test_id("directive-choice")
            .min_width(0)
            .fill_width()
            .background(ColorToken::Surface)
            .padding(spacing_steps(2.0))
            .spacing(spacing_steps(2.0))
            .child(self.title.as_ref().map(|title| {
                text(title.clone())
                    .font(Font::Headline)
                    .level(3)
                    .text_wrap(TextWrap::Words)
            }))
            .child(controls)
            .child(receipt)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

    use super::*;

    const BODY: &str = "- [first] First option\n- [第二] Second option";
    const SEND: &str = "directive-choice-send";
    const NOTE: &str = "directive-choice-note";
    const FIRST: &str = "directive-choice-option-0";
    const SECOND: &str = "directive-choice-option-1";

    #[test]
    fn validates_exact_ids_cardinality_and_option_syntax() {
        let single = Choice::parse("single", Some(" Review "), BODY).unwrap();
        let multi = Choice::parse("multi", None, BODY).unwrap();
        assert_eq!(single.title.as_deref(), Some("Review"));
        assert!(single.accepts(&["第二".into()]));
        assert!(multi.accepts(&["第二".into(), "first".into()]));
        assert!(!single.accepts(&["first".into(), "第二".into()]));
        assert!(!multi.accepts(&[]));
        assert!(!multi.accepts(&["FIRST".into()]));
        assert!(!multi.accepts(&["first".into(), "first".into()]));
        for invalid in [
            "",
            "- [] Label",
            "- [bad key] Label",
            "- [missing] ",
            "- [same] One\n- [same] Two",
            "unexpected\n- [valid] Label",
        ] {
            assert!(
                Choice::parse("single", None, invalid).is_none(),
                "{invalid}"
            );
        }
        assert!(Choice::parse("multiple", None, BODY).is_none());
    }

    #[test]
    fn incomplete_choices_have_no_send_or_edit_controls() {
        let fixture = Fixture::new("single", false);
        let tree = fixture
            .driver
            .app()
            .runtime()
            .window(fixture.window)
            .unwrap()
            .tree();
        assert!(tree.test_ids(FIRST).is_empty());
        assert!(tree.test_ids(NOTE).is_empty());
        assert!(tree.test_ids(SEND).is_empty());
        assert!(tree.subtree(tree.root()).any(|node| {
            tree.text(node)
                .is_some_and(|text| text.text.as_ref() == "First option")
        }));
    }

    #[test]
    fn multi_choice_keeps_its_note_on_retry_and_freezes_after_acknowledgement() {
        let mut fixture = Fixture::new("multi", true);
        fixture.tap(SECOND);
        fixture
            .driver
            .advance_to(Duration::from_millis(80))
            .unwrap();
        fixture.tap(SECOND);
        assert!(fixture.replies().is_empty());

        fixture.activate(SECOND);
        fixture.activate(FIRST);
        let note = "Also check this  ";
        fixture.act(
            NOTE,
            AgentAction::Semantic {
                action: SemanticAction::SetText(note.into()),
            },
        );
        fixture.activate(SEND);
        let reply = (
            vec![String::from("first"), String::from("第二")],
            note.into(),
        );
        assert_eq!(fixture.replies(), vec![reply.clone()]);
        assert_eq!(fixture.status(), ChoiceStatus::Pending);

        fixture.acknowledge(ChoiceStatus::Open);
        fixture.activate(SEND);
        assert_eq!(fixture.replies(), vec![reply.clone(), reply.clone()]);

        fixture.acknowledge(ChoiceStatus::Selected(reply.0));
        let tree = fixture
            .driver
            .app()
            .runtime()
            .window(fixture.window)
            .unwrap()
            .tree();
        assert!(tree.test_ids(SEND).is_empty());
        assert!(tree.test_ids(FIRST).is_empty());
        let [receipt] = tree.test_ids("directive-choice-selected") else {
            panic!("choice should be read-only after the acknowledgement")
        };
        assert!(tree.subtree(*receipt).any(|node| {
            tree.text(node)
                .is_some_and(|text| text.text.as_ref() == "First option, Second option")
        }));
    }

    #[test]
    fn single_choice_sends_only_on_a_native_double_click() {
        let mut fixture = Fixture::new("single", true);
        fixture.tap(SECOND);
        assert!(fixture.replies().is_empty());
        fixture
            .driver
            .advance_to(Duration::from_millis(80))
            .unwrap();
        fixture.tap(SECOND);
        assert_eq!(
            fixture.replies(),
            vec![(vec![String::from("第二")], String::new())]
        );
        assert_eq!(fixture.status(), ChoiceStatus::Pending);
    }

    type Reply = (Vec<String>, String);

    struct Fixture {
        driver: HeadlessDriver,
        window: WindowId,
        status: Signal<ChoiceStatus>,
        replies: Signal<Vec<Reply>>,
    }

    impl Fixture {
        fn new(mode: &str, complete: bool) -> Self {
            let mut driver = HeadlessDriver::default();
            let (status, enabled, replies) = driver
                .app_mut()
                .build(|b| {
                    (
                        b.signal(ChoiceStatus::Open),
                        b.signal(true),
                        b.signal(Vec::new()),
                    )
                })
                .unwrap();
            let choice = Choice::parse(mode, None, BODY).unwrap();
            let window = driver
                .app_mut()
                .open_window(WindowOptions::default(), move |b| {
                    choice.view(
                        b,
                        complete,
                        enabled.read_only(),
                        status.read_only(),
                        move |w, ids, note| {
                            let mut submitted = w.get(replies);
                            submitted.push((ids, note));
                            w.set(replies, submitted);
                            w.set(status, ChoiceStatus::Pending);
                            true
                        },
                    )
                })
                .unwrap();
            Self {
                driver,
                window,
                status,
                replies,
            }
        }

        fn node(&self, id: &str) -> octara::NodeId {
            let tree = self
                .driver
                .app()
                .runtime()
                .window(self.window)
                .unwrap()
                .tree();
            let [node] = tree.test_ids(id) else {
                panic!("expected one node for {id}");
            };
            *node
        }

        fn act(&mut self, id: &str, action: AgentAction) {
            let tree = self
                .driver
                .app()
                .runtime()
                .window(self.window)
                .unwrap()
                .tree();
            let target = tree.guard(self.node(id));
            let receipt = self.driver.execute(AgentRequest::new(
                Some(self.window),
                AgentCommand::Act { target, action },
            ));
            assert!(receipt.ok, "{receipt:?}");
        }

        fn activate(&mut self, id: &str) {
            self.act(
                id,
                AgentAction::Semantic {
                    action: SemanticAction::Activate,
                },
            );
        }

        fn tap(&mut self, id: &str) {
            let node = self.node(id);
            let position = self
                .driver
                .with_sampled_frame(self.window, |frame| {
                    let bounds = frame.visual_bounds(node).unwrap();
                    Point::new(bounds.x + bounds.w / 2.0, bounds.y + bounds.h / 2.0)
                })
                .unwrap();
            self.act(
                id,
                AgentAction::Tap {
                    pos: position,
                    modifiers: Default::default(),
                },
            );
        }

        fn replies(&mut self) -> Vec<Reply> {
            self.driver
                .app_mut()
                .update_window(self.window, |w| w.get(self.replies))
                .unwrap()
        }

        fn status(&mut self) -> ChoiceStatus {
            self.driver
                .app_mut()
                .update_window(self.window, |w| w.get(self.status))
                .unwrap()
        }

        fn acknowledge(&mut self, state: ChoiceStatus) {
            self.driver
                .app_mut()
                .update_window(self.window, |w| w.set(self.status, state))
                .unwrap();
        }
    }
}
