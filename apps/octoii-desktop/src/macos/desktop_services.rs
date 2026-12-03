use std::{os::unix::ffi::OsStrExt, path::Path, sync::Arc};

use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{
    Menu, MenuItem,
    module::{ModuleError, PermissionStatus},
    prelude::{BuildCx, Chord, Key, Modifiers, WindowId, WriteCx},
};
use octara_modules::desktop_shell::{
    GetLaunchAtLogin, GlobalHotkeyPressed, RegisterGlobalHotkey, TrayClicked, TrayConfig,
    TrayMenuSelected, UpsertTray,
};
use octara_modules::network::NetworkHandle;
use octara_modules::notifications::{
    DEEP_LINK_DATA_KEY, GetNotificationPermission, LocalNotification, NotificationSound,
    NotificationTapped, RequestNotificationPermission, ScheduleNotification,
};
use octoii_ui::{App, ThreadNotification, ThreadNotificationKind};

const TRAY_ID: &str = "octoii.workbench";
const SHOW_WORKBENCH: &str = "octoii.show-workbench";
const NOTIFICATION_PROFILE: &str = "octoii.profile";
const NOTIFICATION_THREAD: &str = "octoii.thread";

pub(crate) fn bind(b: &mut BuildCx<'_>, app: App, profile: Arc<str>) {
    let window = b.window();
    b.on_module_event::<NotificationTapped>(move |w, event| {
        let Some(thread) = route(&profile, event) else {
            return;
        };
        let exists = w.with(app.data.catalog, |catalog| {
            catalog.threads.contains_key(thread)
        });
        if exists {
            show(w, window);
            app.select(w, thread);
        }
    });
    b.on_module_event::<TrayClicked>(move |w, event| {
        if event.id == TRAY_ID {
            show(w, window);
        }
    });
    b.on_module_event::<TrayMenuSelected>(move |w, event| {
        if event.tray_id == TRAY_ID && event.item_id == SHOW_WORKBENCH {
            show(w, window);
        }
    });
    b.on_module_event::<GlobalHotkeyPressed>(move |w, event| {
        if event.id == SHOW_WORKBENCH {
            show(w, window);
        }
    });
    b.spawn("Connect desktop shell", move |task| async move {
        task.write(|w| {
            w.call_module(UpsertTray(tray()), |_, result| {
                log_result("create menu bar item", result)
            });
            w.call_module(
                RegisterGlobalHotkey {
                    id: SHOW_WORKBENCH.into(),
                    chord: Chord {
                        key: Key::Char('o'),
                        modifiers: Modifiers::ALT | Modifiers::SHIFT,
                        platform_mod: true,
                    },
                },
                |_, result| log_result("register workbench shortcut", result),
            );
            w.call_module(GetLaunchAtLogin, move |w, result| {
                w.set_if_changed(app.status.launch_at_login, result.ok());
            });
        });
    });
    if let Some(network) = b.context::<NetworkHandle>() {
        let status = network.status();
        b.watch(
            move |r| r.get(status).online,
            move |w, online, _| {
                w.set_if_changed(app.status.network_online, Some(*online));
            },
        );
    }
}

fn tray() -> TrayConfig {
    TrayConfig {
        id: TRAY_ID.into(),
        title: Some("Octoii".into()),
        tooltip: Some("Octoii".into()),
        icon: None,
        menu: Some(Menu {
            name: "Octoii".into(),
            items: vec![MenuItem::Action {
                id: SHOW_WORKBENCH.into(),
                label: "Show Octoii".into(),
                enabled: true,
                checked: None,
                shortcut: None,
            }],
        }),
    }
}

fn show(w: &mut WriteCx<'_>, window: WindowId) {
    if let Some(main) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(main);
        app.unhide(None);
        app.activate();
    }
    w.focus_window(window);
}

pub(super) fn window_is_visible() -> bool {
    MainThreadMarker::new().is_some_and(|main| {
        let app = NSApplication::sharedApplication(main);
        app.isActive()
            && app
                .keyWindow()
                .is_some_and(|window| window.isVisible() && !window.isMiniaturized())
    })
}

pub(crate) fn profile_token(directory: &Path) -> Arc<str> {
    let digest = blake3::derive_key(
        "octoii/v4/notification-profile",
        directory.as_os_str().as_bytes(),
    );
    blake3::Hash::from_bytes(digest).to_hex().as_str().into()
}

pub(crate) fn post(w: &mut WriteCx<'_>, profile: &str, notification: ThreadNotification) {
    let title = match notification.kind {
        ThreadNotificationKind::Completed => "Thread finished",
        ThreadNotificationKind::Approval => "Approval required",
    };
    let thread = notification.thread_id;
    let mut local =
        LocalNotification::new(notification_id(profile, &thread, notification.kind), title);
    local.body = Some(notification.title);
    local.sound = NotificationSound::Silent;
    local.thread_id = Some(thread.clone());
    local
        .data
        .insert(NOTIFICATION_PROFILE.into(), profile.into());
    local
        .data
        .insert(DEEP_LINK_DATA_KEY.into(), deep_link(&thread));
    local.data.insert(NOTIFICATION_THREAD.into(), thread);
    w.call_module(GetNotificationPermission, move |w, result| match result {
        Ok(PermissionStatus::Granted) => schedule(w, local),
        Ok(PermissionStatus::NotDetermined) => {
            w.call_module(
                RequestNotificationPermission,
                move |w, result| match result {
                    Ok(PermissionStatus::Granted) => schedule(w, local),
                    Err(error) => log_result("request notification permission", Err(error)),
                    Ok(_) => {}
                },
            );
        }
        Ok(_) => {}
        Err(error) => log_result("check notification permission", Err(error)),
    });
}

fn schedule(w: &mut WriteCx<'_>, notification: LocalNotification) {
    w.call_module(ScheduleNotification(notification), |_, result| {
        log_result("deliver notification", result)
    });
}

fn log_result(action: &str, result: Result<(), ModuleError>) {
    if let Err(error) = result
        && !matches!(
            error,
            ModuleError::Unavailable | ModuleError::PermissionDenied
        )
    {
        eprintln!("octoii-desktop: cannot {action}: {error}");
    }
}

fn deep_link(thread: &str) -> String {
    format!("octoii://thread/{thread}")
}

pub(crate) fn notification_id(profile: &str, thread: &str, kind: ThreadNotificationKind) -> String {
    let kind = match kind {
        ThreadNotificationKind::Completed => "completed",
        ThreadNotificationKind::Approval => "approval",
    };
    format!("octoii.{kind}.{profile}.{thread}")
}

fn route<'a>(profile: &str, event: &'a NotificationTapped) -> Option<&'a str> {
    if event.action_id.is_some() || event.data.get(NOTIFICATION_PROFILE)?.as_str() != profile {
        return None;
    }
    let thread = event.data.get(NOTIFICATION_THREAD)?;
    let owned = [
        ThreadNotificationKind::Completed,
        ThreadNotificationKind::Approval,
    ]
    .into_iter()
    .any(|kind| event.id == notification_id(profile, thread, kind));
    if !owned || event.data.get(DEEP_LINK_DATA_KEY)? != &deep_link(thread) {
        return None;
    }
    Some(thread)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_require_the_default_action_and_a_matching_profile_and_thread() {
        let profile = "fixture-profile";
        let thread = "fixture-thread";
        let mut event = NotificationTapped {
            id: notification_id(profile, thread, ThreadNotificationKind::Completed),
            action_id: None,
            data: [
                (NOTIFICATION_PROFILE.into(), profile.into()),
                (NOTIFICATION_THREAD.into(), thread.into()),
                (DEEP_LINK_DATA_KEY.into(), deep_link(thread)),
            ]
            .into(),
        };
        assert_eq!(route(profile, &event), Some(thread));
        assert_eq!(route("other-profile", &event), None);

        event.action_id = Some("approve".into());
        assert_eq!(route(profile, &event), None);

        event.action_id = None;
        event
            .data
            .insert(DEEP_LINK_DATA_KEY.into(), deep_link("other-thread"));
        assert_eq!(route(profile, &event), None);
    }
}
