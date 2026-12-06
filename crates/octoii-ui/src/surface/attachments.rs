//! Native picker results and live composer attachment chips.

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara_kit::icons::{FILE_TEXT, IMAGE, PAPERCLIP, X};
use octoii_client::rpc::ComposerAttachment;
use octoii_core::ProcInstance;

use super::doc::Target;
use crate::{
    chrome::{Intent, Shell},
    design::{composer::attachment_chip, controls::icon_action},
};

#[derive(Clone, Copy)]
pub(super) struct Attachments {
    drafts: Signal<Drafts>,
    picking: Signal<Option<Target>>,
}

#[derive(Clone, Default)]
struct Drafts {
    by_target: BTreeMap<ProcInstance, Vec<(u64, Arc<ComposerAttachment>)>>,
    next: u64,
}

impl Attachments {
    pub(super) fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            drafts: b.signal(Drafts::default()),
            picking: b.signal(None),
        }
    }

    pub(super) fn is_picking(self, r: &mut ReadCx<'_>, instance: ProcInstance) -> bool {
        r.with(self.picking, |target| {
            target.is_some_and(|target| target.instance == instance)
        })
    }

    pub(super) fn has_items(self, r: &mut ReadCx<'_>, instance: ProcInstance) -> bool {
        r.with(self.drafts, |drafts| {
            drafts.by_target.contains_key(&instance)
        })
    }

    pub(super) fn for_send(
        self,
        w: &mut WriteCx<'_>,
        instance: ProcInstance,
    ) -> Vec<ComposerAttachment> {
        w.with(self.drafts, |drafts| {
            drafts
                .by_target
                .get(&instance)
                .into_iter()
                .flatten()
                .map(|(_, attachment)| (**attachment).clone())
                .collect()
        })
    }

    pub(super) fn clear(self, w: &mut WriteCx<'_>, instance: ProcInstance) {
        let mut drafts = w.get(self.drafts);
        if drafts.by_target.remove(&instance).is_some() {
            w.set(self.drafts, drafts);
        }
    }

    pub(super) fn finish_pick(self, w: &mut WriteCx<'_>, instance: ProcInstance) -> Option<Target> {
        let target = w
            .get(self.picking)
            .filter(|target| target.instance == instance)?;
        w.set(self.picking, None);
        Some(target)
    }

    pub(super) fn add(
        self,
        w: &mut WriteCx<'_>,
        instance: ProcInstance,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<(), &'static str> {
        if attachments.is_empty() {
            return Ok(());
        }
        ComposerAttachment::validate(&attachments)?;
        let mut drafts = w.get(self.drafts);
        let mut next = drafts.next;
        let items = drafts.by_target.entry(instance).or_default();
        let size = items
            .iter()
            .map(|(_, attachment)| attachment.bytes().len())
            .chain(
                attachments
                    .iter()
                    .map(|attachment| attachment.bytes().len()),
            )
            .sum::<usize>();
        if items.len() + attachments.len() > ComposerAttachment::MAX_COUNT
            || size > ComposerAttachment::MAX_TOTAL_BYTES
        {
            return Err("Choose up to eight attachments within 8 MiB in total.");
        }
        items.extend(attachments.into_iter().map(|attachment| {
            next += 1;
            (next, Arc::new(attachment))
        }));
        drafts.next = next;
        w.set(self.drafts, drafts);
        Ok(())
    }

    pub(super) fn button(
        self,
        target: Target,
        shell: Shell,
        ready: impl Fn(&mut ReadCx<'_>) -> bool + Clone + 'static,
    ) -> El {
        let can_pick = move |r: &mut ReadCx<'_>| r.with(self.picking, Option::is_none) && ready(r);
        let available = can_pick.clone();
        icon_action(
            "agent-attach",
            "Add attachment",
            PAPERCLIP,
            false,
            move |w| {
                if w.read(&available)
                    && shell.post(
                        w,
                        Intent::PickAttachments {
                            instance: target.instance,
                        },
                    )
                {
                    w.set(self.picking, Some(target));
                }
            },
        )
        .disabled(move |r: &mut ReadCx<'_>| !can_pick(r))
    }

    pub(super) fn tray(
        self,
        b: &mut BuildCx<'_>,
        instance: ProcInstance,
        locked: impl Fn(&mut ReadCx<'_>) -> bool + Clone + 'static,
    ) -> El {
        let items = b.derive_list(move |r| {
            r.with(self.drafts, |drafts| {
                drafts.by_target.get(&instance).cloned().unwrap_or_default()
            })
        });
        hstack()
            .test_id("agent-attachment-tray")
            .fill_width()
            .min_width(0)
            .wrap(FlexWrap::Wrap)
            .spacing(6)
            .visible_when(move |r: &mut ReadCx<'_>| self.has_items(r, instance))
            .child(each(items, move |b, &id, item| {
                let attachment = b.read(|r| r.get(item));
                let glyph = if attachment
                    .media_type()
                    .is_some_and(|mime| mime.starts_with("image/"))
                {
                    IMAGE
                } else {
                    FILE_TEXT
                };
                let is_locked = locked.clone();
                attachment_chip(
                    glyph,
                    text(attachment.name().to_owned())
                        .test_id("agent-attachment-label")
                        .font(Font::Caption)
                        .min_width(0)
                        .truncate()
                        .sensitive(),
                    icon_action(
                        "agent-remove-attachment",
                        "Remove attachment",
                        X,
                        false,
                        move |w| {
                            if !w.read(&is_locked) {
                                w.update(self.drafts, |drafts| {
                                    if let Some(items) = drafts.by_target.get_mut(&instance) {
                                        items.retain(|(key, _)| id != *key);
                                        if items.is_empty() {
                                            drafts.by_target.remove(&instance);
                                        }
                                    }
                                });
                            }
                        },
                    )
                    .disabled(locked.clone()),
                )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        WindowMount, app, chrome,
        surface::doc::tests::{agent_snapshot, semantic},
    };
    use octara_inspect::{AgentCommand, AgentRequest, HeadlessDriver};
    use octoii_core::ProcState;

    #[test]
    fn native_selection_is_exact_and_drafts_clear_only_on_send_ack() {
        let (mut snapshot, _, instance) = agent_snapshot();
        snapshot.processes[0].state = ProcState::Idle;
        let mount = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app(mount.clone())).unwrap()[0];
        chrome::update(&mount, driver.app_mut(), window, snapshot).unwrap();
        assert_eq!(
            chrome::take_intent(&mount, driver.app_mut(), window).unwrap(),
            Some(Intent::InspectModel { instance })
        );

        let file =
            ComposerAttachment::new("private-notes.txt".into(), b"private text".to_vec()).unwrap();
        let image =
            ComposerAttachment::new("private-image.png".into(), b"\x89PNG\r\n\x1a\n".to_vec())
                .unwrap();
        let deliver = |driver: &mut HeadlessDriver, target, files| {
            chrome::complete_attachment_pick(&mount, driver.app_mut(), window, target, Ok(files))
                .unwrap();
        };
        let count = |driver: &HeadlessDriver| {
            driver
                .app()
                .runtime()
                .window(window)
                .unwrap()
                .tree()
                .test_ids("agent-attachment-label")
                .len()
        };
        deliver(&mut driver, instance, vec![file.clone()]);
        assert_eq!(count(&driver), 0, "a result must follow an explicit pick");

        semantic(
            &mut driver,
            window,
            "agent-attach",
            SemanticAction::Activate,
        );
        assert_eq!(
            chrome::take_intent(&mount, driver.app_mut(), window).unwrap(),
            Some(Intent::PickAttachments { instance })
        );
        let stale = ProcInstance {
            instance_gen: instance.instance_gen + 1,
            ..instance
        };
        deliver(&mut driver, stale, vec![file.clone()]);
        assert_eq!(count(&driver), 0);
        deliver(&mut driver, instance, vec![file, image.clone()]);
        assert_eq!(count(&driver), 2);
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(
            tree.test_ids("agent-attachment-label")
                .iter()
                .all(|&node| { tree.is_semantically_sensitive(node) })
        );
        let observe = driver.execute(AgentRequest::new(Some(window), AgentCommand::Observe));
        assert!(observe.ok);
        let semantic_tree = format!("{:?}", observe.semantic);
        assert!(!semantic_tree.contains("private-"));
        assert!(!semantic_tree.contains("private text"));

        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [remove, _] = tree.test_ids("agent-remove-attachment") else {
            panic!("expected two removable attachments");
        };
        let target = tree.guard(*remove);
        assert!(
            driver
                .execute(AgentRequest::new(
                    Some(window),
                    AgentCommand::Act {
                        target,
                        action: octara_inspect::AgentAction::Semantic {
                            action: SemanticAction::Activate
                        },
                    }
                ))
                .ok
        );
        assert_eq!(count(&driver), 1);
        semantic(
            &mut driver,
            window,
            "agent-composer-input",
            SemanticAction::SetText("Keep my draft".into()),
        );
        for result in [Err("Send rejected".into()), Ok(())] {
            semantic(&mut driver, window, "agent-send", SemanticAction::Activate);
            assert_eq!(
                chrome::take_intent(&mount, driver.app_mut(), window).unwrap(),
                Some(Intent::Send {
                    instance,
                    text: "Keep my draft".into(),
                    attachments: vec![image.clone()],
                }),
            );
            assert_eq!(count(&driver), 1);
            let success = result.is_ok();
            chrome::complete_send(&mount, driver.app_mut(), window, instance, result).unwrap();
            assert_eq!(count(&driver), usize::from(!success));
        }
    }
}
