use std::{
    collections::BTreeSet,
    net::IpAddr,
    time::{Duration, SystemTime},
};

use tokio::time::Instant;

const RESUME_THRESHOLD: Duration = Duration::from_secs(6);

#[derive(Default)]
pub(super) struct Tracker(Option<Sample>);

struct Sample {
    wall: SystemTime,
    active: Instant,
    addresses: BTreeSet<IpAddr>,
}

pub(super) struct Change {
    pub resumed: bool,
    pub suspend_gap: Duration,
}

impl Tracker {
    pub(super) fn observe(
        &mut self,
        wall: SystemTime,
        active: Instant,
        addresses: BTreeSet<IpAddr>,
        native_resume: bool,
    ) -> Option<Change> {
        let previous = self.0.replace(Sample {
            wall,
            active,
            addresses,
        })?;
        let sample = self.0.as_ref()?;
        let elapsed = active.saturating_duration_since(previous.active);
        let wall_elapsed = wall.duration_since(previous.wall).unwrap_or_default();
        let gap = wall_elapsed.saturating_sub(elapsed);
        let resumed = native_resume || elapsed >= RESUME_THRESHOLD || gap >= RESUME_THRESHOLD;
        if resumed || sample.addresses != previous.addresses {
            return Some(Change {
                resumed,
                suspend_gap: if gap >= RESUME_THRESHOLD
                    || native_resume && gap >= Duration::from_millis(500)
                {
                    gap
                } else {
                    Duration::ZERO
                },
            });
        }
        None
    }
}

pub(super) async fn wait_sample(
    tick: &mut tokio::time::Interval,
    wake: &mut Option<tokio::sync::watch::Receiver<u64>>,
) -> bool {
    let Some(receiver) = wake else {
        tick.tick().await;
        return false;
    };
    tokio::select! {
        biased;
        changed = receiver.changed() => {
            if changed.is_err() {
                *wake = None;
                false
            } else {
                true
            }
        }
        _ = tick.tick() => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_repairs_a_stopped_clock_and_network_changes_do_not_taint_turns() {
        let wall = SystemTime::UNIX_EPOCH;
        let start = Instant::now();
        let first = ["192.168.0.2".parse().unwrap()].into();
        let second = ["100.101.2.3".parse().unwrap()].into();
        let mut tracker = Tracker::default();
        assert!(
            tracker
                .observe(wall, start, BTreeSet::new(), false)
                .is_none()
        );
        let change = tracker
            .observe(
                wall + Duration::from_secs(1),
                start + Duration::from_secs(1),
                first,
                false,
            )
            .unwrap();
        assert!(!change.resumed);
        assert_eq!(change.suspend_gap, Duration::ZERO);

        let change = tracker
            .observe(
                wall + Duration::from_secs(31),
                start + Duration::from_secs(2),
                second,
                false,
            )
            .unwrap();
        assert!(change.resumed);
        assert_eq!(change.suspend_gap, Duration::from_secs(29));
    }
}
