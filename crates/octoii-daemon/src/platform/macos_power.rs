use std::{
    ffi::{CStr, c_char, c_void},
    io, ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::watch;

type Cf = *const c_void;
type NotificationPort = *mut c_void;
type InterestCallback = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void);

// IOKit messages use err_system(0x38) and the common subsystem pages.
const CAN_SLEEP: u32 = 0xe000_0270;
const WILL_SLEEP: u32 = 0xe000_0280;
const POWERED_ON: u32 = 0xe000_0300;
const UTF8: u32 = 0x0800_0100;
const ASSERTION_ON: u32 = 255;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSGetProvidingPowerSourceType(snapshot: Cf) -> Cf;
    fn IOPSCopyPowerSourcesInfo() -> Cf;
    fn IOPMAssertionCreateWithName(kind: Cf, level: u32, name: Cf, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
    fn IORegisterForSystemPower(
        context: *mut c_void,
        port: *mut NotificationPort,
        callback: InterestCallback,
        notifier: *mut u32,
    ) -> u32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IOAllowPowerChange(connection: u32, notice: isize) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IONotificationPortGetRunLoopSource(port: NotificationPort) -> Cf;
    fn IONotificationPortDestroy(port: NotificationPort);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: Cf;
    fn CFStringCreateWithCString(allocator: Cf, text: *const c_char, encoding: u32) -> Cf;
    fn CFEqual(left: Cf, right: Cf) -> u8;
    fn CFRelease(value: Cf);
    fn CFRunLoopGetCurrent() -> Cf;
    fn CFRunLoopAddSource(run_loop: Cf, source: Cf, mode: Cf);
    fn CFRunLoopRemoveSource(run_loop: Cf, source: Cf, mode: Cf);
    fn CFRunLoopRunInMode(mode: Cf, seconds: f64, return_after_source: u8) -> i32;
}

struct OwnedCf(Cf);

impl OwnedCf {
    fn new(value: Cf) -> Option<Self> {
        (!value.is_null()).then_some(Self(value))
    }

    fn string(value: &CStr) -> Option<Self> {
        // SAFETY: the string is NUL-terminated and the default CF allocator is used.
        Self::new(unsafe { CFStringCreateWithCString(ptr::null(), value.as_ptr(), UTF8) })
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        // SAFETY: OwnedCf receives a non-null +1 result from Create or Copy.
        unsafe { CFRelease(self.0) };
    }
}

fn ac_power() -> bool {
    let Some(expected) = OwnedCf::string(c"AC Power") else {
        return false;
    };
    // SAFETY: Copy returns a retained power snapshot and Get borrows from it.
    unsafe {
        let Some(snapshot) = OwnedCf::new(IOPSCopyPowerSourcesInfo()) else {
            return false;
        };
        let source = IOPSGetProvidingPowerSourceType(snapshot.0);
        !source.is_null() && CFEqual(source, expected.0) != 0
    }
}

#[derive(Default)]
pub(super) struct IdleSleepAssertion(Option<u32>);

impl IdleSleepAssertion {
    pub(super) fn update(&mut self, working: bool) -> io::Result<()> {
        if !super::should_assert(working, working && ac_power()) {
            return self.release();
        }
        if self.0.is_none() {
            let kind = OwnedCf::string(c"PreventUserIdleSystemSleep")
                .ok_or_else(|| io::Error::other("could not allocate assertion type"))?;
            let name = OwnedCf::string(c"Octoii active local processes")
                .ok_or_else(|| io::Error::other("could not allocate assertion name"))?;
            let mut id = 0;
            // SAFETY: both CFStrings are retained for this call and the out pointer is valid.
            let status =
                unsafe { IOPMAssertionCreateWithName(kind.0, ASSERTION_ON, name.0, &mut id) };
            if status != 0 {
                return Err(io::Error::other(format!(
                    "IOPM assertion creation failed ({status:#x})"
                )));
            }
            self.0 = Some(id);
        }
        Ok(())
    }

    fn release(&mut self) -> io::Result<()> {
        if let Some(id) = self.0 {
            // SAFETY: the assertion ID belongs to this process and is held by self.
            let status = unsafe { IOPMAssertionRelease(id) };
            if status != 0 {
                return Err(io::Error::other(format!(
                    "IOPM assertion release failed ({status:#x})"
                )));
            }
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for IdleSleepAssertion {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub(super) struct WakeObserver {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WakeObserver {
    pub(super) fn start(wake: watch::Sender<u64>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let observer = stop.clone();
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("octoii-wake".into())
            .spawn(move || observe(wake, &observer, ready))?;
        match started.recv_timeout(Duration::from_secs(2)) {
            Ok(true) => {}
            Ok(false) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                return Err(io::Error::other("could not register for macOS system wake"));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Release);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "macOS wake registration timed out",
                ));
            }
        }
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for WakeObserver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Context {
    wake: watch::Sender<u64>,
    connection: u32,
}

fn observe(wake: watch::Sender<u64>, stop: &AtomicBool, ready: std::sync::mpsc::SyncSender<bool>) {
    let mut context = Context {
        wake,
        connection: 0,
    };
    let mut port = ptr::null_mut();
    let mut notifier = 0;
    // SAFETY: callbacks execute on this thread's run loop, with context alive
    // until registration, its source, and the port have all been removed.
    unsafe {
        context.connection = IORegisterForSystemPower(
            ptr::from_mut(&mut context).cast(),
            &mut port,
            power_changed,
            &mut notifier,
        );
        let source = if port.is_null() {
            ptr::null()
        } else {
            IONotificationPortGetRunLoopSource(port)
        };
        if context.connection != 0 && !source.is_null() {
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
            let _ = ready.send(true);
            while !stop.load(Ordering::Acquire) {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, 0);
            }
            CFRunLoopRemoveSource(run_loop, source, kCFRunLoopDefaultMode);
        } else {
            let _ = ready.send(false);
        }
        if notifier != 0 {
            IODeregisterForSystemPower(&mut notifier);
        }
        if !port.is_null() {
            IONotificationPortDestroy(port);
        }
        if context.connection != 0 {
            IOServiceClose(context.connection);
        }
    }
}

unsafe extern "C" fn power_changed(
    context: *mut c_void,
    _: u32,
    event: u32,
    argument: *mut c_void,
) {
    // SAFETY: register passes the live Context to this thread's run loop.
    let context = unsafe { &*context.cast::<Context>() };
    match event {
        CAN_SLEEP | WILL_SLEEP => {
            // SAFETY: IOKit supplied the acknowledgement ID for this connection.
            let _ = unsafe { IOAllowPowerChange(context.connection, argument as isize) };
        }
        POWERED_ON => context
            .wake
            .send_modify(|generation| *generation = generation.saturating_add(1)),
        _ => {}
    }
}
