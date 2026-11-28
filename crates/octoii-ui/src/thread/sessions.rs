use octara::prelude::*;

use crate::App;

/// Keep the current and last conversation mounted. Drafts and reading positions
/// keep their sessions until the user sends the draft or leaves the reading position.
#[derive(Clone, Copy)]
pub(crate) struct ThreadSessions {
    pub(crate) threads: StateList<String, ()>,
    reading: StateList<String, ()>,
}

impl ThreadSessions {
    pub(super) fn bind(b: &mut BuildCx<'_>, app: App) -> Self {
        let threads = b.list::<String, ()>();
        let reading = b.list::<String, ()>();
        let mut current = None;
        let mut previous = None;
        b.watch(
            move |r| (r.get(app.layout.current), r.keys(reading)),
            move |w, (selected, reading), _| {
                if let Some(thread) = selected {
                    if current.as_ref() != Some(thread) {
                        previous = current.replace(thread.clone());
                    }
                    if w.get_row(threads, thread).is_none() {
                        w.push_row(threads, thread.clone(), ());
                    }
                }
                for thread in w.read(|r| r.keys(threads)) {
                    let visited =
                        current.as_ref() == Some(&thread) || previous.as_ref() == Some(&thread);
                    if !visited
                        && !reading.contains(&thread)
                        && w.read(|r| app.with_thread_draft(r, &thread, str::is_empty))
                    {
                        w.remove_row(threads, &thread);
                    }
                }
            },
        );
        Self { threads, reading }
    }

    pub(super) fn keep_reading(self, w: &mut WriteCx<'_>, thread: &str) {
        let key = thread.to_owned();
        if w.get_row(self.reading, &key).is_none() {
            w.push_row(self.reading, key, ());
        }
    }

    pub(super) fn release_reading(self, w: &mut WriteCx<'_>, thread: &str) {
        w.remove_row(self.reading, &thread.to_owned());
    }
}

pub(crate) fn thread_selected(b: &mut BuildCx<'_>, app: App, thread: &str) -> ReadSignal<bool> {
    let thread = thread.to_owned();
    b.memo(move |r| r.with(app.layout.current, |id| id.as_deref() == Some(&thread)))
}
