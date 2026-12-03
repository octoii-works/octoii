//! Native browser and sandboxed HTML preview.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use octara::prelude::*;
use octara_kit::icons;
use octara_kit::text_field;
use octara_modules::webview::{
    NavigationDecision, NavigationState, WebViewCommand, WebViewEvent, WebViewProfile,
    WebViewProps, WebViewSandboxPolicy,
};
use octoii_ui_core::{App, design::primitives::IconAction};

use super::{ViewOwner, quiet, status};
use crate::panel::{PanelState, TabKey, close_tab};

const BROWSER_NATIVE: &str = "panel-browser-native";
const ADDRESS: &str = "panel-browser-url";

#[derive(Clone, Default)]
pub struct BrowserAddressFocus(Arc<AtomicBool>);

impl BrowserAddressFocus {
    fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

pub(super) fn html_preview(b: &mut BuildCx<'_>, app: App, document: &str) -> El {
    if !b.read(|r| app.platform(r).native_browser()) {
        return status("This host does not have an embedded HTML preview.");
    }
    let restrictions = WebViewSandboxPolicy::restrict_to(std::iter::empty::<&str>())
        .expect("empty origin list is valid");
    let document = format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'\">{document}"
    );
    octara_modules::webview::view(
        WebViewProps::html(document)
            .profile(WebViewProfile::Ephemeral)
            .sandbox(restrictions),
    )
    .role(Role::WebView)
    .label("HTML preview")
    .w(rel(1.0))
    .min_h(220)
    .grow(1.)
}

enum BrowserAddress {
    Page,
    Editing(String),
    Submitted(String),
}

#[derive(Clone, Copy)]
struct BrowserState {
    requested: Signal<String>,
    mount: Signal<u64>,
    page: Signal<NavigationState>,
    failure: Signal<Option<String>>,
}

impl BrowserState {
    fn new(b: &mut BuildCx<'_>, url: String) -> Self {
        Self {
            requested: b.signal(url),
            mount: b.signal(0),
            page: b.signal(NavigationState::default()),
            failure: b.signal(None),
        }
    }

    fn address(self, r: &mut ReadCx<'_>, input: Signal<BrowserAddress>) -> String {
        r.with(input, |input| match input {
            BrowserAddress::Editing(draft) | BrowserAddress::Submitted(draft) => {
                Some(draft.clone())
            }
            BrowserAddress::Page => None,
        })
        .or_else(|| r.with(self.page, |page| page.url.clone()))
        .unwrap_or_else(|| r.get(self.requested))
    }

    fn submit(
        self,
        w: &mut WriteCx<'_>,
        address: Signal<BrowserAddress>,
        owner: &ViewOwner,
    ) -> Result<(), &'static str> {
        let input = w.read(|r| self.address(r, address));
        let url = normalize_address(&input).ok_or("Enter an HTTP or HTTPS address.")?;
        w.set(address, BrowserAddress::Submitted(url.clone()));
        w.set(self.failure, None);
        if owner.key == TabKey::Browser {
            owner.panel.set_browser_url(w, &owner.thread, url.clone());
        }
        if w.set_if_changed(self.requested, url.clone()) {
            return Ok(());
        }
        if w.read(|r| owner.app.platform(r).native_browser()) {
            if w.with(self.page, |page| page.url.as_deref() == Some(url.as_str())) {
                octara_modules::webview::send(w, BROWSER_NATIVE, WebViewCommand::Reload);
            } else {
                // A new instance loads the submitted source when history has moved
                // away from it. The module only navigates on a source change.
                w.set(self.page, NavigationState::default());
                w.update(self.mount, |mount| *mount = mount.wrapping_add(1));
            }
        }
        Ok(())
    }

    fn on_event(
        self,
        w: &mut WriteCx<'_>,
        owner: &ViewOwner,
        address: Signal<BrowserAddress>,
        event: &WebViewEvent,
    ) {
        match event {
            WebViewEvent::Navigation(page) => {
                let url_changed = w.with(self.page, |previous| page.url != previous.url);
                if let Some(url) = page.url.as_ref().filter(|_| url_changed) {
                    if !w.with(address, |address| {
                        matches!(address, BrowserAddress::Editing(_))
                    }) {
                        w.set(address, BrowserAddress::Page);
                    }
                    if owner.key == TabKey::Browser && is_web_url(url) {
                        owner.panel.set_browser_url(w, &owner.thread, url.clone());
                    }
                    w.set_if_changed(self.failure, None);
                }
                w.set_if_changed(self.page, page.clone());
            }
            WebViewEvent::Loaded { .. } => {
                w.set_if_changed(self.failure, None);
            }
            WebViewEvent::Failed { error } => {
                w.set(self.failure, Some(error.clone()));
            }
            WebViewEvent::NavigationBlocked(request)
                if request.main_frame && !request.new_window =>
            {
                w.set(
                    self.failure,
                    Some("The browser only opens HTTP or HTTPS pages.".into()),
                );
            }
            _ => {}
        }
    }
}

pub(super) fn browser_tab(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let panel = PanelState::from_context(b);
    let existing = b.read(|r| panel.browser_url(r, thread)).unwrap_or_default();
    let owner = ViewOwner::new(app, panel, thread, TabKey::Browser, "browser".into());
    browser(b, owner, &existing)
}

pub(super) fn browser(b: &mut BuildCx<'_>, owner: ViewOwner, url: &str) -> El {
    let state = BrowserState::new(b, url.into());
    let address = b.signal(BrowserAddress::Page);
    let focus = BrowserAddressFocus::default();
    b.provide(focus.clone());
    let shortcut_focus = focus.clone();
    let validation = b.signal(None);
    let has_page = b.memo(move |r| r.with(state.requested, |url| is_web_url(url)));
    let value = b.binding(
        move |r| state.address(r, address),
        move |w, draft| w.set(address, BrowserAddress::Editing(draft)),
    );
    let app = owner.app;
    let platform = b.read(|r| app.platform(r));
    let native = platform.native_browser();
    let submit_owner = owner.clone();
    let external = b.memo(move |r| {
        r.with(state.page, |page| page.url.clone())
            .unwrap_or_else(|| r.get(state.requested))
    });
    let shortcuts = [
        ("mod+[", "browser.back", "Back", BrowserAction::Back),
        (
            "mod+]",
            "browser.forward",
            "Forward",
            BrowserAction::Forward,
        ),
        (
            "mod+r",
            "browser.reload",
            "Reload or Stop",
            BrowserAction::Reload,
        ),
    ];
    b.menus(move |r| {
        if r.get(app.layout.commands_open)
            || r.get(app.layout.settings_open)
            || r.with(app.security, Option::is_some)
        {
            return Vec::new();
        }
        vec![Menu {
            name: "Browser".into(),
            items: shortcuts
                .into_iter()
                .map(|(shortcut, command, label, action)| MenuItem::Action {
                    id: command.into(),
                    label: label.into(),
                    enabled: r.with(state.page, |page| action.command(page).is_some()),
                    checked: None,
                    shortcut: Some(shortcut.into()),
                })
                .collect(),
        }]
    });
    for (shortcut, command, _, _) in shortcuts {
        b.on_chord(
            shortcut.parse().expect("valid browser shortcut"),
            move |w| {
                if !w.get(app.layout.commands_open) && !w.get(app.layout.settings_open) {
                    w.request_command(command);
                }
            },
        );
    }

    col()
        .test_id("panel-browser")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .on_command("browser.address", move |w| {
            shortcut_focus.request();
            w.focus(ADDRESS);
        })
        .on_command("browser.back", move |w| {
            navigate(w, state.page, BrowserAction::Back)
        })
        .on_command("browser.forward", move |w| {
            navigate(w, state.page, BrowserAction::Forward)
        })
        .on_command("browser.reload", move |w| {
            navigate(w, state.page, BrowserAction::Reload)
        })
        .child(
            navigation_row().child((
                browser_control(state.page, BrowserAction::Back),
                browser_control(state.page, BrowserAction::Forward),
                keyed(
                    move |r| r.with(state.page, |page| page.loading),
                    move |_, &loading| control(state.page, BrowserAction::Reload, loading),
                ),
                text_field(value)
                    .test_id(ADDRESS)
                    .label("Web address")
                    .placeholder("Enter an address")
                    .text_family(FontFamilyToken::Mono)
                    .text_xs()
                    .grow(1.)
                    .min_w(0)
                    .submit_on_enter()
                    .on_focus(move |_| focus.request())
                    .configure_editor(move |editor| {
                        editor.on_key(move |w, event| {
                            if event.key != Key::Escape || !event.modifiers.is_empty() {
                                return false;
                            }
                            w.set(address, BrowserAddress::Page);
                            w.set(validation, None);
                            true
                        })
                    })
                    .on_submit(move |w| {
                        let error = state
                            .submit(w, address, &submit_owner)
                            .err()
                            .map(str::to_owned);
                        w.set_if_changed(validation, error);
                    })
                    .build()
                    .border(0.0)
                    .bg(Color::TRANSPARENT)
                    .rounded_md()
                    .when(State::FOCUS_WITHIN, |style| {
                        style
                            .bg(ColorToken::SurfaceSelected)
                            .ring(1.0)
                            .ring_color(ColorToken::Focus.alpha(0.45))
                    }),
                IconAction::ghost(icons::ARROW_SQUARE_OUT, "Open in system browser")
                    .size(24.0)
                    .test_id("panel-browser-external")
                    .on_press(move |w| {
                        if let Err(error) = platform.open_url(&w.get(external)) {
                            app.report(w, error);
                        }
                    })
                    .build()
                    .disabled(bind(move |r| r.with(external, |url| !is_web_url(url)))),
            )),
        )
        .child(browser_error(validation, "panel-browser-error"))
        .child(browser_error(state.failure, "panel-browser-load-error"))
        .child(show(
            move |r| !r.get(has_page),
            |_| status("Enter a web address to open the browser."),
        ))
        .child(show(
            move |r| r.get(has_page),
            move |_| {
                if !native {
                    return status("Embedded browsing is unavailable on this host.").into_view();
                }
                let owner = owner.clone();
                keyed(
                    move |r| r.get(state.mount),
                    move |_, _| {
                        let owner = owner.clone();
                        octara_modules::webview::view(bind(move |r| {
                            browser_props(r.get(state.requested))
                        }))
                        .role(Role::WebView)
                        .label("Web page")
                        .test_id(BROWSER_NATIVE)
                        .grow(1.)
                        .min_h(0)
                        .min_w(0)
                        .on_typed_native::<WebViewEvent>(
                            move |w, _, event| {
                                state.on_event(w, &owner, address, event);
                            },
                        )
                    },
                )
            },
        ))
}

pub(super) fn preview_page(b: &mut BuildCx<'_>, owner: ViewOwner, document: &str) -> El {
    col()
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(navigation_row().child((quiet("HTML preview").grow(1.0), close_button(&owner))))
        .child(html_preview(b, owner.app, document).min_h(0))
}

#[ui]
fn navigation_row() -> El {
    row()
        .test_id("panel-browser-navigation")
        .h(32)
        .shrink(0.)
        .min_w(0)
        .items_center()
        .gap_1()
        .px_4()
}

fn close_button(owner: &ViewOwner) -> El {
    let owner = owner.clone();
    IconAction::ghost(icons::X, "Close browser tab")
        .size(24.0)
        .test_id("panel-browser-close")
        .on_press(move |w| close_tab(w, owner.app, owner.panel, &owner.thread, &owner.key))
        .build()
}

pub(super) fn browser_inline(url: &str, title: Option<&str>) -> El {
    col()
        .test_id("inline-browser")
        .min_w(0)
        .gap(3)
        .p_2()
        .children(
            page_title(title, url)
                .filter(|title| *title != url)
                .map(|title| {
                    text(title)
                        .test_id("inline-browser-title")
                        .text_size(FontSizeToken::Sm)
                        .text_weight(500)
                }),
        )
        .child(
            quiet(url)
                .test_id("inline-browser-url")
                .selectable(true)
                .text_wrap(TextWrap::Words),
        )
}

fn page_title<'a>(title: Option<&'a str>, url: &'a str) -> Option<&'a str> {
    title
        .filter(|title| !title.trim().is_empty())
        .or_else(|| Some(url).filter(|url| !url.is_empty()))
}

fn browser_error(error: Signal<Option<String>>, id: &'static str) -> impl IntoView {
    show(
        move |r| r.with(error, Option::is_some),
        move |_| status(bind(move |r| r.get(error).unwrap_or_default())).test_id(id),
    )
}

fn browser_props(url: String) -> WebViewProps {
    WebViewProps::url(url).on_navigation(|request| {
        if request.new_window || (request.main_frame && !is_web_url(&request.url)) {
            NavigationDecision::Cancel
        } else {
            NavigationDecision::Allow
        }
    })
}

#[derive(Clone, Copy)]
enum BrowserAction {
    Back,
    Forward,
    Reload,
}

impl BrowserAction {
    fn command(self, page: &NavigationState) -> Option<WebViewCommand> {
        match self {
            Self::Back => page.can_go_back.then_some(WebViewCommand::GoBack),
            Self::Forward => page.can_go_forward.then_some(WebViewCommand::GoForward),
            Self::Reload if page.loading => Some(WebViewCommand::StopLoading),
            Self::Reload => page.url.as_ref().map(|_| WebViewCommand::Reload),
        }
    }
}

fn navigate(w: &mut WriteCx<'_>, page: Signal<NavigationState>, action: BrowserAction) {
    if let Some(command) = w.with(page, |page| action.command(page)) {
        octara_modules::webview::send(w, BROWSER_NATIVE, command);
    }
}

fn browser_control(page: Signal<NavigationState>, action: BrowserAction) -> El {
    control(page, action, false)
}

fn control(page: Signal<NavigationState>, action: BrowserAction, loading: bool) -> El {
    let (glyph, label, id) = match action {
        BrowserAction::Back => (icons::ARROW_LEFT, "Back", "panel-browser-back"),
        BrowserAction::Forward => (icons::ARROW_RIGHT, "Forward", "panel-browser-forward"),
        BrowserAction::Reload if loading => (icons::X, "Stop loading", "panel-browser-stop"),
        BrowserAction::Reload => (icons::ARROW_CLOCKWISE, "Reload", "panel-browser-reload"),
    };
    IconAction::ghost(glyph, label)
        .size(24.0)
        .test_id(id)
        .on_press(move |w| navigate(w, page, action))
        .build()
        .disabled(bind(move |r| {
            r.with(page, |page| action.command(page).is_none())
        }))
}

fn normalize_address(input: &str) -> Option<String> {
    let value = input.trim();
    if value
        .split_once("://")
        .is_some_and(|(prefix, _)| !prefix.contains(['/', '?', '#']))
    {
        return is_web_url(value).then(|| value.to_owned());
    }
    let authority = value.split(['/', '?', '#']).next()?;
    let host = if let Some(after) = authority.strip_prefix("[::1]") {
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
        "[::1]"
    } else {
        authority.split(':').next()?
    };
    let scheme = if host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]")
    {
        "http"
    } else {
        "https"
    };
    let url = format!("{scheme}://{value}");
    is_web_url(&url).then_some(url)
}

fn is_web_url(value: &str) -> bool {
    !value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
        && value
            .split_once("://")
            .is_some_and(|(_, authority)| !authority.starts_with('/'))
        && url::Url::parse(value).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::normalize_address;

    #[test]
    fn address_uses_http_for_loopback_and_https_for_other_hosts() {
        for (input, expected) in [
            ("localhost", "http://localhost"),
            ("LOCALHOST:5173/path", "http://LOCALHOST:5173/path"),
            ("127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("[::1]:8443/path", "http://[::1]:8443/path"),
            (" example.com/path ", "https://example.com/path"),
            (
                "example.com/?url=https://example.org",
                "https://example.com/?url=https://example.org",
            ),
            ("localhost.example", "https://localhost.example"),
            ("http://example.com", "http://example.com"),
            ("https://localhost", "https://localhost"),
        ] {
            assert_eq!(normalize_address(input).as_deref(), Some(expected));
        }
        for input in [
            "",
            "file:///tmp/page",
            "javascript://example.com",
            "two words",
            "example.com:invalid",
            "https://:443",
            "https:///example.com",
            "https://name:key@example.com",
        ] {
            assert_eq!(normalize_address(input), None);
        }
    }
}
