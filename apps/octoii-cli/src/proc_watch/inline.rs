//! A bounded live footer with committed entries written into native scrollback.

mod input;
mod model;
mod screen;

use std::{io, time::Instant};

use octoii_core::ProcRecord;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc::{Receiver, Sender},
};

use super::{Command, Update};
use crate::tty::{self, RawInput};

use input::Keys;
use model::Model;
use screen::Screen;

const MAX_LIVE_ROWS: usize = 13;

pub(super) async fn run(
    proc: ProcRecord,
    mut updates: Receiver<Update>,
    commands: Sender<Command>,
) -> io::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut resize = signal(SignalKind::window_change())?;
    let input = RawInput::activate()?;
    let mut screen = Screen::new(io::stdout())?;
    let mut model = Model::new(proc);
    let mut keys = Keys::default();
    let start = Instant::now();
    let mut bytes = [0; 4096];
    let (mut columns, mut rows) = dimensions();
    screen.paint(model.footer(columns, rows))?;

    loop {
        tokio::select! {
            _ = interrupt.recv() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            _ = hangup.recv() => return Ok(()),
            _ = resize.recv() => (columns, rows) = dimensions(),
            count = RawInput::read(&input, &mut bytes) => {
                let count = count?;
                if count == 0 {
                    return Ok(());
                }
                for key in keys.feed(&bytes[..count]) {
                    if !model.key(key, &commands) {
                        return Ok(());
                    }
                }
            }
            update = updates.recv() => {
                let Some(update) = update else { return Ok(()); };
                // Bound the batch so a burst of entries still yields to keyboard input.
                let batch = std::iter::once(update)
                    .chain(std::iter::from_fn(|| updates.try_recv().ok()))
                    .take(32);
                for update in batch {
                    if !present(update, &mut model, &mut screen, start)? {
                        return Ok(());
                    }
                }
            }
        }
        screen.paint(model.footer(columns, rows))?;
    }
}

fn present(
    update: Update,
    model: &mut Model,
    screen: &mut Screen<impl io::Write>,
    start: Instant,
) -> io::Result<bool> {
    if matches!(update, Update::End) {
        return Ok(false);
    }
    if let Some(history) = model.update(update, start.elapsed()) {
        screen.commit(&history)?;
    }
    Ok(true)
}

fn dimensions() -> (usize, usize) {
    let size = tty::size(io::stdout())
        .ok()
        .filter(|size| size.is_valid())
        .unwrap_or_default();
    let columns = usize::from(size.cols).saturating_sub(1).clamp(1, 512);
    let rows = usize::from(size.rows)
        .saturating_sub(1)
        .clamp(1, MAX_LIVE_ROWS);
    (columns, rows)
}

#[cfg(test)]
mod tests;
