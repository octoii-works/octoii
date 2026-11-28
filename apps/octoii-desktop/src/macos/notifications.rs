use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
};
use objc2_app_kit::NSApplication;
use objc2_foundation::{
    NSBundle, NSData, NSDictionary, NSError, NSObject, NSObjectProtocol, NSString, NSUUID,
    ns_string,
};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use octoii_ui::{ThreadNotification, ThreadNotificationKind};
use tokio::sync::watch;

pub(super) struct ThreadNotifications {
    delegate: Retained<NotificationDelegate>,
}

impl ThreadNotifications {
    pub(super) fn install(profile: &Path) -> Option<Self> {
        MainThreadMarker::new()?;
        // UserNotifications requires an application bundle. Its singleton can abort in a bare binary.
        let bundle = NSBundle::mainBundle();
        if bundle.bundleIdentifier().is_none()
            || bundle.bundleURL().pathExtension().as_deref() != Some(ns_string!("app"))
        {
            return None;
        }

        let (routes, _) = watch::channel(None);
        let delegate = NotificationDelegate::new(DelegateState {
            routes,
            profile: profile.to_owned(),
        });
        // The center holds its delegate weakly. Keep it alive for the desktop bridge.
        UNUserNotificationCenter::currentNotificationCenter()
            .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Some(Self { delegate })
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Option<String>> {
        self.delegate.ivars().routes.subscribe()
    }

    pub(super) fn notify(&self, notification: ThreadNotification) {
        let profile = self.delegate.ivars().profile.clone();
        if let Some(main) = MainThreadMarker::new() {
            consider(main, profile, notification);
        } else {
            DispatchQueue::main().exec_async(move || {
                let main = MainThreadMarker::new().expect("main dispatch queue");
                consider(main, profile, notification);
            });
        }
    }
}

fn consider(main: MainThreadMarker, profile: PathBuf, notification: ThreadNotification) {
    let app = NSApplication::sharedApplication(main);
    if app.isActive()
        && app
            .keyWindow()
            .is_some_and(|window| window.isVisible() && !window.isMiniaturized())
    {
        return;
    }
    let authorization = RcBlock::new(move |granted: Bool, error: *mut NSError| {
        // SAFETY: The completion handler receives a valid NSError pointer or null.
        if let Some(error) = unsafe { error.as_ref() } {
            eprintln!("octoii-desktop: cannot request notification authorization: {error}");
        }
        if granted.as_bool() {
            post(&profile, &notification);
        }
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert,
            &authorization,
        );
}

fn post(profile: &Path, notification: &ThreadNotification) {
    let thread_id = NSString::from_str(&notification.thread_id);
    let profile = NSData::with_bytes(profile.as_os_str().as_bytes());
    let payload = NSDictionary::<NSString, AnyObject>::from_slices(
        &[ns_string!("octoii.thread"), ns_string!("octoii.profile")],
        &[thread_id.as_ref(), profile.as_ref()],
    );
    let content = UNMutableNotificationContent::new();
    content.setTitle(match notification.kind {
        ThreadNotificationKind::Completed => ns_string!("Thread finished"),
        ThreadNotificationKind::Approval => ns_string!("Approval required"),
    });
    content.setBody(&NSString::from_str(&notification.title));
    content.setThreadIdentifier(&thread_id);
    // SAFETY: Both keys are strings, and the string and data values are property-list objects.
    unsafe { content.setUserInfo(payload.cast_unchecked()) };
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSUUID::UUID().UUIDString(),
        &content,
        None,
    );
    let completion = RcBlock::new(|error: *mut NSError| {
        // SAFETY: The completion handler receives a valid NSError pointer or null.
        if let Some(error) = unsafe { error.as_ref() } {
            eprintln!("octoii-desktop: cannot deliver thread notification: {error}");
        }
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, Some(&completion));
}

struct DelegateState {
    routes: watch::Sender<Option<String>>,
    profile: PathBuf,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "OctoiiThreadNotificationDelegate"]
    #[ivars = DelegateState]
    struct NotificationDelegate;

    unsafe impl NSObjectProtocol for NotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn present_notification(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion
                .call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn receive_response(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            if let Some(thread) = clicked_thread(response, &self.ivars().profile) {
                let routes = self.ivars().routes.clone();
                DispatchQueue::main().exec_async(move || {
                    let main = MainThreadMarker::new().expect("main dispatch queue");
                    focus_window(main);
                    routes.send_replace(Some(thread));
                });
            }
            completion.call(());
        }
    }
);

impl NotificationDelegate {
    fn new(state: DelegateState) -> Retained<Self> {
        // SAFETY: NSObject's initializer accepts this allocated subclass with initialized ivars.
        unsafe { msg_send![super(Self::alloc().set_ivars(state)), init] }
    }
}

fn clicked_thread(response: &UNNotificationResponse, profile: &Path) -> Option<String> {
    // SAFETY: Apple exposes this notification action as a static Objective-C string.
    if &*response.actionIdentifier() != unsafe { UNNotificationDefaultActionIdentifier } {
        return None;
    }
    let payload = response.notification().request().content().userInfo();
    let saved_profile = payload
        .objectForKey(ns_string!("octoii.profile").as_ref())?
        .downcast::<NSData>()
        .ok()?;
    if saved_profile.to_vec() != profile.as_os_str().as_bytes() {
        return None;
    }
    let thread = payload
        .objectForKey(ns_string!("octoii.thread").as_ref())?
        .downcast::<NSString>()
        .ok()?;
    Some(thread.to_string())
}

fn focus_window(main: MainThreadMarker) {
    let app = NSApplication::sharedApplication(main);
    app.unhide(None);
    app.activate();
    let window = app.mainWindow().or_else(|| {
        app.windows()
            .iter()
            .find(|window| window.canBecomeMainWindow())
    });
    if let Some(window) = window {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
        window.makeKeyAndOrderFront(None);
    }
}
