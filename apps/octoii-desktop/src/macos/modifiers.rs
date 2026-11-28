use std::ptr::NonNull;

use block2::RcBlock;
use dispatch2::MainThreadBound;
use objc2::{
    MainThreadMarker,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSApplicationDidBecomeActiveNotification, NSApplicationDidResignActiveNotification, NSEvent,
    NSEventMask, NSEventModifierFlags,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};
use tokio::sync::watch;

pub(super) struct PrimaryModifier {
    receiver: watch::Receiver<bool>,
    _monitor: MainThreadBound<Monitor>,
}

impl PrimaryModifier {
    pub(super) fn install() -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let (sender, receiver) = watch::channel(false);
        let monitor = Monitor::install(sender, main)?;
        Some(Self {
            receiver,
            _monitor: MainThreadBound::new(monitor, main),
        })
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.receiver.clone()
    }
}

struct Monitor {
    events: Retained<AnyObject>,
    center: Retained<NSNotificationCenter>,
    activity: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],
}

impl Monitor {
    fn install(sender: watch::Sender<bool>, _main: MainThreadMarker) -> Option<Self> {
        let event_sender = sender.clone();
        let on_flags_changed = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit keeps the supplied event alive while the monitor runs.
            let flags = unsafe { event.as_ref() }.modifierFlags();
            publish(&event_sender, flags.contains(NSEventModifierFlags::Command));
            event.as_ptr()
        });
        // SAFETY: This runs on the main thread and returns AppKit's original event unchanged.
        let events = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::FlagsChanged,
                &on_flags_changed,
            )
        }?;

        let inactive_sender = sender.clone();
        let on_inactive = RcBlock::new(move |_: NonNull<NSNotification>| {
            publish(&inactive_sender, false);
        });
        let on_active = RcBlock::new(move |_: NonNull<NSNotification>| {
            let flags = NSEvent::modifierFlags_class();
            publish(&sender, flags.contains(NSEventModifierFlags::Command));
        });
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: Both blocks capture a thread-safe sender. The names are AppKit constants.
        let activity = unsafe {
            [
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSApplicationDidResignActiveNotification),
                    None,
                    None,
                    &on_inactive,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSApplicationDidBecomeActiveNotification),
                    None,
                    None,
                    &on_active,
                ),
            ]
        };
        Some(Self {
            events,
            center,
            activity,
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // SAFETY: MainThreadBound releases this on the main thread using the original tokens.
        unsafe {
            NSEvent::removeMonitor(&self.events);
            for observer in &self.activity {
                self.center.removeObserver(observer.as_ref());
            }
        }
    }
}

fn publish(sender: &watch::Sender<bool>, value: bool) {
    sender.send_if_modified(|held| std::mem::replace(held, value) != value);
}
