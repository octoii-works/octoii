//! Native browser tab, address bar, and in-page find.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{button, icon_button, separator, text_field};
use octara_webview::{
    NavigationDecision, NavigationState, WebViewCommand, WebViewEvent, WebViewProfile,
    WebViewProps, WebViewSandboxPolicy,
};
use octoii_core::view::{ViewAnchor, ViewKind};
use octoii_ui_core::{App, PlatformBridge};

use super::{ViewOwner, quiet, status, toolbar};
use crate::panel::{PanelState, TabKey};

const BROWSER_NATIVE: &str = "panel-browser-native";
const BROWSER_FIND: &str = "panel-browser-find";
const BROWSER_FIND_QUERY: &str = "panel-browser-find-query";
const BROWSER_FIND_COMMAND: &str = "panel.browser.find";
const BROWSER_FOCUS_FIND_COMMAND: &str = "panel.browser.focus-find";

pub(super) fn html_preview(b: &mut BuildCx<'_>, app: App, document: &str) -> El {
    if !b.read(|r| app.platform(r).native_browser()) {
        return status("This host does not have an embedded HTML preview.");
    }
    let restrictions = WebViewSandboxPolicy::restrict_to(std::iter::empty::<&str>())
        .expect("empty origin list is valid");
    let document = format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'\">{document}"
    );
    octara_webview::view(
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
        let url = input.trim();
        if !is_web_url(url) {
            return Err("Enter an HTTP or HTTPS URL.");
        }
        w.set(address, BrowserAddress::Submitted(url.into()));
        w.set(self.failure, None);
        owner.panel.set_browser_url(w, &owner.thread, url.into());
        if w.set_if_changed(self.requested, url.into()) {
            return Ok(());
        }
        if w.read(|r| owner.app.platform(r).native_browser()) {
            if w.with(self.page, |page| page.url.as_deref() == Some(url)) {
                octara_webview::send(w, BROWSER_NATIVE, WebViewCommand::Reload);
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
        address: Option<Signal<BrowserAddress>>,
        event: &WebViewEvent,
    ) {
        match event {
            WebViewEvent::Navigation(page) => {
                let url_changed = w.with(self.page, |previous| page.url != previous.url);
                if let Some(url) = page.url.as_ref().filter(|_| url_changed) {
                    if let Some(address) = address
                        && w.with(address, |value| {
                            matches!(value, BrowserAddress::Submitted(_))
                        })
                    {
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
    let address = b.signal(BrowserAddress::Page);
    let state = BrowserState::new(b, existing);
    let value = b.binding(
        move |r| state.address(r, address),
        move |w, draft| w.set(address, BrowserAddress::Editing(draft)),
    );
    let owner = ViewOwner::new(app, panel, thread, TabKey::Browser, "browser".into());
    let submit_owner = owner.clone();
    let validation = b.signal(None);
    let submit = move |w: &mut WriteCx<'_>| {
        let error = state
            .submit(w, address, &submit_owner)
            .err()
            .map(str::to_owned);
        w.set_if_changed(validation, error);
    };
    let has_url = b.memo(move |r| r.with(state.requested, |url| is_web_url(url)));
    col()
        .test_id("panel-browser")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .child(
                    text_field(value)
                        .test_id("panel-browser-url")
                        .label("Web address")
                        .placeholder("https://")
                        .grow(1.)
                        .min_w(0)
                        .on_submit(submit.clone()),
                )
                .child(
                    button("Go")
                        .sm()
                        .secondary()
                        .test_id("panel-browser-go")
                        .on_press(submit),
                ),
        )
        .child(separator())
        .child(browser_error(validation, "panel-browser-error"))
        .child(show(
            move |r| !r.get(has_url),
            |_| status("Enter a web address to open the browser."),
        ))
        .child(show(
            move |r| r.get(has_url),
            move |b| browser_content(b, owner.clone(), state, Some(address)),
        ))
}

pub(super) fn browser(b: &mut BuildCx<'_>, owner: ViewOwner, url: &str) -> El {
    let state = BrowserState::new(b, url.into());
    browser_content(b, owner, state, None)
}

pub(super) fn browser_inline(url: &str, title: Option<&str>) -> El {
    col()
        .test_id("inline-browser")
        .min_w(0)
        .gap(3)
        .p(8)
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

fn browser_content(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    state: BrowserState,
    address: Option<Signal<BrowserAddress>>,
) -> El {
    let platform = b.read(|r| owner.app.platform(r));
    let native =
        platform.native_browser() && b.read(|r| r.with(state.requested, |url| is_web_url(url)));
    let app = owner.app;
    let actual_url = b.memo(move |r| {
        if native {
            r.with(state.page, |page| page.url.clone())
                .unwrap_or_default()
        } else {
            r.get(state.requested)
        }
    });
    let event_owner = owner.clone();
    let mut body = col()
        .test_id("panel-browser-page")
        .min_h(0)
        .min_w(0)
        .grow(1.)
        .basis(0);
    let find = native.then(|| BrowserFind::new(b, app));
    if let Some(find) = find {
        body = body
            .on_command(BROWSER_FIND_COMMAND, move |w| find.open(w, app))
            .on_command(BROWSER_FOCUS_FIND_COMMAND, |w| w.focus(BROWSER_FIND_QUERY))
            .on_key(move |w, event| find.escape(w, event));
    }

    let open = platform.clone();
    let tools = toolbar()
        .gap(4)
        .children(native.then(|| browser_navigation(state.page)))
        .child(
            quiet(bind(move |r| {
                let page = r.get(state.page);
                let requested = r.get(state.requested);
                page_title(
                    page.title.as_deref(),
                    page.url.as_deref().unwrap_or(&requested),
                )
                .unwrap_or_default()
                .to_owned()
            }))
            .test_id("panel-browser-title")
            .text_overflow(TextOverflow::Ellipsis)
            .min_w(0)
            .grow(1.),
        )
        .children(find.map(|find| {
            icon_button(icons::SEARCH)
                .label("Find in page")
                .test_id(BROWSER_FIND)
                .on_press(move |w| find.open(w, app))
        }))
        .child(
            icon_button(icons::EXTERNAL_LINK)
                .label("Open in browser")
                .test_id("panel-browser-external")
                .disabled(bind(move |r| r.with(actual_url, |url| !is_web_url(url))))
                .on_press(move |w| {
                    if let Err(error) = open.open_url(&w.get(actual_url)) {
                        app.report(w, error);
                    }
                }),
        )
        .child(
            icon_button(icons::PAPERCLIP)
                .label("Add page reference")
                .test_id("panel-browser-reference")
                .disabled(bind(move |r| {
                    r.with(actual_url, |url| !is_web_url(url))
                        || r.with(state.page, |page| page.loading)
                }))
                .on_press(move |w| {
                    let url = w.get(actual_url);
                    let mut owner = owner.clone();
                    if owner.key == TabKey::Browser {
                        owner.id = format!("browser:{url}");
                    }
                    if native {
                        capture_browser(w, owner, url, platform.as_ref());
                    } else {
                        owner.stage_text(w, ViewKind::Browser, ViewAnchor::Whole, &url, None);
                    }
                }),
        );
    body.child(tools)
        .children(find.map(BrowserFind::bar))
        .child(browser_error(state.failure, "panel-browser-load-error"))
        .children(native.then(|| {
            keyed(
                move |r| r.get(state.mount),
                move |_, _| {
                    let owner = event_owner.clone();
                    // The macOS default underlay keeps Octara popups above the live page.
                    octara_webview::view(bind(move |r| browser_props(r.get(state.requested))))
                        .role(Role::WebView)
                        .label("Web page")
                        .test_id(BROWSER_NATIVE)
                        .grow(1.)
                        .min_h(0)
                        .min_w(0)
                        .on_typed_native::<WebViewEvent>(move |w, _, event| {
                            state.on_event(w, &owner, address, event);
                        })
                },
            )
        }))
        .children((!native).then(|| status("Embedded browsing is unavailable for this page.")))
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

fn browser_navigation(page: Signal<NavigationState>) -> El {
    row()
        .gap(4)
        .child(
            browser_button(
                icons::ARROW_LEFT,
                "Back",
                "panel-browser-back",
                WebViewCommand::GoBack,
            )
            .disabled(bind(move |r| r.with(page, |page| !page.can_go_back))),
        )
        .child(
            browser_button(
                icons::ARROW_RIGHT,
                "Forward",
                "panel-browser-forward",
                WebViewCommand::GoForward,
            )
            .disabled(bind(move |r| r.with(page, |page| !page.can_go_forward))),
        )
        .child(keyed(
            move |r| r.with(page, |page| page.loading),
            move |_, loading| {
                if *loading {
                    browser_button(
                        icons::SQUARE,
                        "Stop loading",
                        "panel-browser-stop",
                        WebViewCommand::StopLoading,
                    )
                } else {
                    browser_button(
                        icons::REFRESH_CW,
                        "Reload",
                        "panel-browser-reload",
                        WebViewCommand::Reload,
                    )
                    .disabled(bind(move |r| r.with(page, |page| page.url.is_none())))
                }
            },
        ))
}

fn browser_button(icon: icons::LucideIcon, label: &str, id: &str, command: WebViewCommand) -> El {
    icon_button(icon)
        .label(label)
        .test_id(id)
        .on_press(move |w| {
            octara_webview::send(w, BROWSER_NATIVE, command.clone());
        })
        .build()
}

fn capture_browser(
    w: &mut WriteCx<'_>,
    owner: ViewOwner,
    url: String,
    platform: &dyn PlatformBridge,
) {
    let (send, mut receive) = channel();
    platform.snapshot_browser(
        &url,
        Box::new(move |result| {
            let _ = send.send(result);
        }),
    );
    let app = owner.app;
    let runtime = app.runtime(w);
    w.spawn_in(
        app.scope,
        "Capture browser evidence",
        move |task| async move {
            let Some(result) = task.recv(&mut receive).await else {
                return;
            };
            let evidence = match result {
                Ok(bytes) => runtime
                    .stage_evidence(&owner.thread, bytes, "image/png".into())
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error),
            };
            task.write(move |w| match evidence {
                Ok(evidence) => {
                    owner.stage(w, ViewKind::Browser, ViewAnchor::Whole, evidence, Some(url))
                }
                Err(error) => app.report(w, error),
            });
        },
    );
}

#[derive(Clone, Copy)]
struct BrowserFind {
    visible: Signal<bool>,
    query: Signal<String>,
}

#[derive(Clone, Copy)]
enum FindDirection {
    Next,
    Previous,
}

impl BrowserFind {
    fn new(b: &mut BuildCx<'_>, app: App) -> Self {
        let find = Self {
            visible: b.signal(false),
            query: b.signal(String::new()),
        };
        b.on_chord("mod+f".parse().expect("valid find shortcut"), |w| {
            w.request_command(BROWSER_FIND_COMMAND);
        });
        b.menus(move |r| {
            if !browser_find_available(r, app) {
                return Vec::new();
            }
            vec![Menu {
                name: "Browser".into(),
                items: vec![MenuItem::Action {
                    id: BROWSER_FIND_COMMAND.into(),
                    label: "Find in Page…".into(),
                    enabled: true,
                    checked: None,
                    shortcut: Some("mod+f".into()),
                }],
            }]
        });
        find
    }

    fn open(self, w: &mut WriteCx<'_>, app: App) {
        if !w.read(|r| browser_find_available(r, app)) {
            return;
        }
        w.set_if_changed(self.visible, true);
        w.request_command_after_commit(BROWSER_FOCUS_FIND_COMMAND);
    }

    fn close(self, w: &mut WriteCx<'_>) {
        octara_webview::send(w, BROWSER_NATIVE, WebViewCommand::ClearFind);
        w.set(self.visible, false);
        w.set(self.query, String::new());
        w.focus(BROWSER_FIND);
    }

    fn escape(self, w: &mut WriteCx<'_>, event: &KeyEvent) -> bool {
        if event.key != Key::Escape || !event.modifiers.is_empty() || !w.get(self.visible) {
            return false;
        }
        self.close(w);
        true
    }

    fn search(self, w: &mut WriteCx<'_>, direction: FindDirection) {
        let query = w.get(self.query);
        let command = if query.is_empty() {
            WebViewCommand::ClearFind
        } else {
            WebViewCommand::Find {
                query,
                backwards: matches!(direction, FindDirection::Previous),
                case_sensitive: false,
            }
        };
        octara_webview::send(w, BROWSER_NATIVE, command);
    }

    fn bar(self) -> impl IntoView {
        show(
            move |r| r.get(self.visible),
            move |_| {
                toolbar()
                    .test_id("panel-browser-find-bar")
                    .child(
                        text_field(self.query.into())
                            .test_id(BROWSER_FIND_QUERY)
                            .label("Find in page")
                            .placeholder("Find in page")
                            .grow(1.)
                            .min_w(0)
                            .configure_editor(|editor| {
                                editor.on_key(move |w, event| self.escape(w, event))
                            })
                            .on_input(move |w, _| self.search(w, FindDirection::Next))
                            .on_submit(move |w| self.search(w, FindDirection::Next)),
                    )
                    .child(
                        icon_button(icons::CHEVRON_UP)
                            .label("Previous match")
                            .test_id("panel-browser-find-previous")
                            .on_press(move |w| self.search(w, FindDirection::Previous)),
                    )
                    .child(
                        icon_button(icons::CHEVRON_DOWN)
                            .label("Next match")
                            .test_id("panel-browser-find-next")
                            .on_press(move |w| self.search(w, FindDirection::Next)),
                    )
                    .child(
                        icon_button(icons::X)
                            .label("Close find")
                            .test_id("panel-browser-find-close")
                            .on_press(move |w| self.close(w)),
                    )
            },
        )
    }
}

fn browser_find_available(r: &mut ReadCx<'_>, app: App) -> bool {
    !(r.get(app.layout.commands_open)
        || r.get(app.layout.settings_open)
        || (r.get(app.layout.compact) && r.get(app.layout.sidebar_open)))
}

fn is_web_url(value: &str) -> bool {
    let Some((scheme, location)) = value.split_once("://") else {
        return false;
    };
    let valid_scheme = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let host = location.split(['/', '?', '#']).next().unwrap_or_default();
    valid_scheme
        && !host.is_empty()
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}
