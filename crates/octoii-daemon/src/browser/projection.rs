//! Keep native connection details and page credentials outside agent-visible results.

use crate::error::DaemonError;
use octoii_core::{
    GateError, HostId,
    browser::{BrowserError, BrowserTarget, PageState, PageView},
};
use octoii_protocol::browser::BrowserCitation;
use octoii_script::{Host, Limits, Progress, Script};

type Result<T> = std::result::Result<T, DaemonError>;

const ELEMENTS: usize = 256;
const DIAGNOSTICS: usize = 64;
const TEXT: usize = 1024;

pub(crate) fn initial_state(target: &BrowserTarget) -> PageState {
    let state = PageState {
        loading: true,
        ..PageState::default()
    };
    safe_state(state, target)
}

pub(crate) fn safe_target(target: &BrowserTarget) -> BrowserTarget {
    match target {
        BrowserTarget::Url(url) => BrowserTarget::Url(public_url(url)),
        BrowserTarget::HostPort { host, port, path } => BrowserTarget::HostPort {
            host: *host,
            port: *port,
            path: scrub(path.split('?').next().unwrap_or("/"), TEXT),
        },
    }
}

pub(crate) fn safe_state(mut state: PageState, target: &BrowserTarget) -> PageState {
    state.url = match safe_target(target) {
        BrowserTarget::Url(configured) => {
            // A private address may only exist in the native transport DTO.
            if state.url.is_empty() {
                configured
            } else {
                public_url(&state.url)
            }
        }
        BrowserTarget::HostPort { host, port, path } => format!("hostport://{host}:{port}{path}"),
    };
    state.title = scrub(&state.title, 256);
    state.evaluation = None;
    state
}

pub(crate) fn observed_target(configured: &BrowserTarget, observed: &str) -> Option<BrowserTarget> {
    let url = url::Url::parse(observed).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let target = match configured {
        BrowserTarget::Url(_) if matches!(url.scheme(), "http" | "https") => {
            BrowserTarget::Url(observed.into())
        }
        BrowserTarget::HostPort { host, port, .. }
            if url.port_or_known_default() == Some(*port)
                && (url.scheme() == "http" && url.host_str() == Some("127.0.0.1")
                    || url.scheme() == "hostport"
                        && url
                            .host_str()
                            .and_then(|current| current.parse::<HostId>().ok())
                            == Some(*host)) =>
        {
            BrowserTarget::HostPort {
                host: *host,
                port: *port,
                path: url.path().into(),
            }
        }
        _ => return None,
    };
    let target = safe_target(&target);
    target.validate().ok()?;
    Some(target)
}

pub(crate) fn sanitize_host_view(
    view: &mut PageView,
    configured: &BrowserTarget,
) -> Option<BrowserTarget> {
    let observed = observed_target(configured, &view.state.url);
    sanitize_view(view, observed.as_ref().unwrap_or(configured));
    observed
}

pub(crate) fn project_host_state(state: PageState, configured: &BrowserTarget) -> PageState {
    let observed = observed_target(configured, &state.url);
    safe_state(state, observed.as_ref().unwrap_or(configured))
}

fn public_url(value: &str) -> String {
    let Ok(mut url) = url::Url::parse(value) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return String::new();
    }
    url.set_query(None);
    url.set_fragment(None);
    scrub(url.as_str(), 2048)
}

pub(crate) fn sanitize_view(view: &mut PageView, target: &BrowserTarget) {
    view.state = safe_state(std::mem::take(&mut view.state), target);
    view.elements.truncate(ELEMENTS);
    view.elements
        .retain(|element| valid_ref(&element.reference));
    for element in &mut view.elements {
        element.role = scrub(&element.role, 48);
        element.name = scrub(&element.name, 256);
        element.parent = element.parent.take().filter(|parent| valid_ref(parent));
    }
    view.diagnostics.truncate(DIAGNOSTICS);
    for diagnostic in &mut view.diagnostics {
        diagnostic.message = scrub(&diagnostic.message, TEXT);
    }
    // Only an independently authorized PaintedCapture can add a screenshot.
    view.screenshot = None;
}

fn valid_ref(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
}

fn scrub(value: &str, limit: usize) -> String {
    let folded = value.to_ascii_lowercase();
    let sensitive = [
        "authorization",
        "set-cookie",
        "cookie",
        "password",
        "passwd",
        "bearer ",
        "access_token",
        "refresh_token",
        "api_key",
        "x-api-key",
        "client_secret",
        "secret_key",
        "private key",
        "-----begin",
        "sessionid=",
        "session_id=",
        "ghp_",
        "gho_",
        "sk-",
        "akia",
    ];
    if sensitive.iter().any(|key| folded.contains(key))
        || value
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|token| token.len() >= 32)
    {
        return "<redacted>".into();
    }
    let mut output = String::with_capacity(value.len().min(limit));
    for ch in value.chars() {
        if output.len() + ch.len_utf8() > limit {
            break;
        }
        if !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            output.push(ch);
        }
    }
    output
}

pub(crate) fn cite_text(cite: BrowserCitation) -> Result<String> {
    use std::fmt::Write;

    let selector = scrub(&cite.selector, 512);
    let markup = scrub(&cite.markup, 4 * 1024);
    if selector.trim().is_empty() || cite.rect.width == 0 || cite.rect.height == 0 {
        return Err(GateError::Browser(BrowserError::StaleElement).into());
    }
    let mut text = format!(
        "Browser citation (untrusted page evidence)\nSelector: {selector}\nBounds: {}, {} · {} × {}\n",
        cite.rect.x, cite.rect.y, cite.rect.width, cite.rect.height,
    );
    writeln!(text, "Markup: {markup}").expect("String writes cannot fail");
    for item in cite.diagnostics.into_iter().take(8) {
        writeln!(text, "Page diagnostic: {}", scrub(&item.message, 384))
            .expect("String writes cannot fail");
    }
    Ok(text)
}

pub(super) fn evaluate(view: Box<PageView>, expression: &str) -> Result<PageState> {
    let mut state = view.state.clone();
    let view = serde_json::to_string(&view).map_err(|_| {
        GateError::Browser(BrowserError::Driver(
            "unable to encode page projection".into(),
        ))
    })?;
    // A separate VM sees only this sanitized projection. It has no WebView,
    // network, storage, cookie API, native handle, or host tool bindings.
    let source = format!("const page = {view};\nreturn ({expression});");
    let host = Host {
        namespace: "browser",
        functions: &[],
        limits: Limits {
            memory_max: 4 << 20,
            steps_max: 10_000,
        },
        seed: 0,
        search: None,
    };
    let (_, progress) = Script::start(&source, &host, 0);
    match progress {
        Progress::Returned(value) => {
            state.evaluation = value.map(|value| scrub(&value, 4096));
            Ok(state)
        }
        _ => Err(GateError::Browser(BrowserError::Driver(
            "approved expression did not return a bounded value".into(),
        ))
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_url_credentials_and_tunnel_tokens() {
        let target = BrowserTarget::HostPort {
            host: octoii_core::HostId([7; 32]),
            port: 8080,
            path: "/app?auth=hidden".into(),
        };
        let state = PageState {
            url: "http://127.0.0.1:3333/private/".into(),
            title: "Cookie: sensitive".into(),
            ..Default::default()
        };
        let safe = safe_state(state, &target);
        assert!(safe.url.ends_with(":8080/app"));
        assert!(!safe.url.contains("127.0.0.1"));
        assert_eq!(safe.title, "<redacted>");
        assert_eq!(
            public_url("https://site.test/a?token=private#private"),
            "https://site.test/a"
        );
        assert!(public_url("https://name:password@site.test/").is_empty());
        assert_eq!(scrub(&"a".repeat(64), TEXT), "<redacted>");
    }

    #[tokio::test]
    async fn expression_sees_projection_but_has_no_browser_apis() {
        let browser = crate::browser::BrowserService::new(
            octoii_runtime::HostClock::new(),
            Default::default(),
            crate::automation::worker_pool::WorkerPool::start().unwrap(),
        );
        let page = || PageView {
            state: PageState {
                title: "Fixture".into(),
                ..PageState::default()
            },
            elements: Vec::new(),
            diagnostics: Vec::new(),
            cursor: 0,
            screenshot: None,
        };
        let result = browser
            .evaluate(Box::new(page()), "page.state.title".into())
            .await
            .unwrap();
        assert_eq!(result.evaluation.as_deref(), Some("\"Fixture\""));
        assert!(
            browser
                .evaluate(Box::new(page()), "document.cookie".into())
                .await
                .is_err()
        );
        assert!(
            browser
                .evaluate(Box::new(page()), "fetch('https://site.test')".into())
                .await
                .is_err()
        );
    }
}
