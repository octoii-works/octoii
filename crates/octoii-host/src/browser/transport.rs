use octoii_core::browser::{
    BrowserDiagnosticKind, BrowserError, BrowserModifier, BrowserOp, BrowserRect, BrowserTarget,
    PageElement, normalize_http_url,
};
use octoii_protocol::browser::{BrowserCitation, BrowserUpload, MAX_BROWSER_UPLOAD_BYTES};
use serde::{Deserialize, Serialize};

pub(super) const MAX_ELEMENTS: usize = 128;
pub(super) const MAX_DIAGNOSTICS: usize = 64;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum BridgeCommand {
    Inspect,
    Act { human: bool, operation: Action },
    Cite { id: String },
    CancelCite,
    Control { human: bool },
}

// This vocabulary is the only script input. Arbitrary evaluation and upload
// paths never reach the document, including via serialized request fields.
#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum Action {
    Navigate {
        url: String,
    },
    Back,
    Forward,
    Reload,
    Click {
        target: String,
    },
    Type {
        target: String,
        text: String,
        clear: bool,
    },
    Press {
        key: String,
        shift: bool,
        control: bool,
        alt: bool,
        meta: bool,
    },
    Select {
        target: String,
        values: Vec<String>,
    },
    Hover {
        target: String,
    },
    Scroll {
        target: Option<String>,
        dx: i32,
        dy: i32,
    },
    Upload {
        target: String,
        files: Vec<BrowserUpload>,
    },
}

impl Action {
    pub(super) fn upload(target: String, files: Vec<BrowserUpload>) -> Result<Self, BrowserError> {
        if !valid_ref(&target) {
            return Err(BrowserError::StaleElement);
        }
        let count = files
            .iter()
            .try_fold(0usize, |total, file| total.checked_add(file.bytes.len()));
        if !(1..=8).contains(&files.len())
            || count.is_none_or(|size| size > MAX_BROWSER_UPLOAD_BYTES)
            || files.iter().any(|file| {
                file.name.is_empty()
                    || file.name.len() > 255
                    || matches!(file.name.as_str(), "." | "..")
                    || file
                        .name
                        .contains(|c: char| c.is_control() || matches!(c, '/' | '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            })
        {
            return Err(BrowserError::InvalidRequest(
                "invalid approved file upload".into(),
            ));
        }
        Ok(Self::Upload { target, files })
    }

    pub(super) fn checked(op: BrowserOp, origin: &str) -> Result<Self, BrowserError> {
        op.validate()?;
        Ok(match op {
            BrowserOp::Navigate {
                target: BrowserTarget::Url(url),
            } => {
                let remote = NativeUrl::parse(&url)?;
                if remote.origin != origin {
                    return Err(BrowserError::InvalidRequest(
                        "navigation leaves the authorized origin".into(),
                    ));
                }
                Self::Navigate { url: remote.url }
            }
            BrowserOp::Navigate { .. } => {
                return Err(unavailable(
                    "HostPort navigation requires a resolved native mount",
                ));
            }
            BrowserOp::Back => Self::Back,
            BrowserOp::Forward => Self::Forward,
            BrowserOp::Reload => Self::Reload,
            BrowserOp::Click { target } => Self::Click { target },
            BrowserOp::Type {
                target,
                text,
                clear,
            } => Self::Type {
                target,
                text,
                clear,
            },
            BrowserOp::Press { key, modifiers } => Self::Press {
                key,
                shift: modifiers.contains(&BrowserModifier::Shift),
                control: modifiers.contains(&BrowserModifier::Control),
                alt: modifiers.contains(&BrowserModifier::Alt),
                meta: modifiers.contains(&BrowserModifier::Meta),
            },
            BrowserOp::Select { target, values } => Self::Select { target, values },
            BrowserOp::Hover { target } => Self::Hover { target },
            BrowserOp::Scroll { target, dx, dy } => Self::Scroll { target, dx, dy },
            BrowserOp::Resize { .. } => {
                return Err(unavailable(
                    "live viewport resize is not supported by this native view",
                ));
            }
            BrowserOp::Upload { .. } => {
                return Err(unavailable(
                    "the native file picker cannot bind an upload to an exact element",
                ));
            }
            BrowserOp::Dialog { .. } => {
                return Err(unavailable(
                    "native dialogs cannot be held for an asynchronous reply",
                ));
            }
            BrowserOp::Eval { .. } => {
                return Err(unavailable(
                    "native evaluation is restricted to the browser controller",
                ));
            }
        })
    }
}

pub(super) struct NativeUrl {
    pub(super) url: String,
    pub(super) origin: String,
}

impl NativeUrl {
    pub(super) fn parse(value: &str) -> Result<Self, BrowserError> {
        let url = normalize_http_url(value)?;
        let (scheme, rest) = url.split_once("://").expect("normalized HTTP URL");
        let authority = rest
            .split(['/', '?', '#'])
            .next()
            .expect("normalized HTTP authority");
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            url,
        })
    }
}

pub(super) fn unavailable(reason: &str) -> BrowserError {
    BrowserError::Unimplemented(reason.into())
}

pub(super) fn bad_reply() -> BrowserError {
    BrowserError::Driver("invalid native browser reply".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BridgeReply {
    pub(super) ok: bool,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) page: Option<String>,
    #[serde(default)]
    pub(super) elements: Vec<PageElement>,
    #[serde(default)]
    pub(super) diagnostics: Vec<RawDiagnostic>,
}

impl BridgeReply {
    pub(super) fn success(&self) -> Result<&str, BrowserError> {
        if !self.ok {
            return Err(match self.error.as_deref() {
                Some("controlled") => BrowserError::HumanControlled,
                Some("stale") => BrowserError::StaleElement,
                Some("unavailable") => {
                    unavailable("this element does not support the requested action")
                }
                _ => bad_reply(),
            });
        }
        self.page
            .as_deref()
            .filter(|page| valid_page(page))
            .ok_or_else(bad_reply)
    }

    pub(super) fn take_elements(&mut self) -> Result<Vec<PageElement>, BrowserError> {
        use std::collections::BTreeSet;

        let mut elements = std::mem::take(&mut self.elements);
        if elements.len() > MAX_ELEMENTS {
            return Err(bad_reply());
        }
        let mut refs = BTreeSet::new();
        for element in &mut elements {
            if !valid_ref(&element.reference)
                || element
                    .parent
                    .as_ref()
                    .is_some_and(|parent| !refs.contains(parent))
                || !refs.insert(element.reference.clone())
                || !valid_word(&element.role)
                || element.rect.is_some_and(|rect| !valid_rect(rect))
            {
                return Err(bad_reply());
            }
            element.name = safe_label(&element.name);
        }
        Ok(elements)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawDiagnostic {
    pub(super) seq: u64,
    pub(super) kind: BrowserDiagnosticKind,
    code: RawCode,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum RawCode {
    Status(u16),
    Label(String),
}

impl RawDiagnostic {
    pub(super) fn message(&self) -> Result<String, BrowserError> {
        match (&self.kind, &self.code) {
            (BrowserDiagnosticKind::Console, RawCode::Label(label)) => match label.as_str() {
                "error" => Ok("Console error".into()),
                "warn" => Ok("Console warning".into()),
                "info" | "log" => Ok("Console message".into()),
                _ => Err(bad_reply()),
            },
            (BrowserDiagnosticKind::PageError, RawCode::Label(label)) => match label.as_str() {
                "exception" => Ok("Uncaught page error".into()),
                "rejection" => Ok("Unhandled promise rejection".into()),
                _ => Err(bad_reply()),
            },
            (BrowserDiagnosticKind::RequestFailed, RawCode::Status(code @ 400..=599)) => {
                Ok(format!("HTTP request failed ({code})"))
            }
            (BrowserDiagnosticKind::RequestFailed, RawCode::Label(label)) if label == "network" => {
                Ok("Network request failed".into())
            }
            _ => Err(bad_reply()),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Picked {
    pub(super) capability: String,
    pub(super) id: String,
    pub(super) page: String,
    #[serde(default)]
    pub(super) diagnostics: Vec<RawDiagnostic>,
    selector: Option<String>,
    tag: Option<String>,
    name: Option<String>,
    rect: Option<BrowserRect>,
}

impl Picked {
    pub(super) fn citation(&self) -> Result<BrowserCitation, BrowserError> {
        let selector = self
            .selector
            .as_deref()
            .filter(|s| valid_selector(s))
            .ok_or(BrowserError::StaleElement)?;
        let tag = self
            .tag
            .as_deref()
            .filter(|tag| valid_word(tag))
            .ok_or_else(bad_reply)?;
        let rect = self
            .rect
            .filter(|rect| valid_rect(*rect) && rect.width > 0 && rect.height > 0)
            .ok_or(BrowserError::StaleElement)?;
        let tag = match tag {
            "a" | "article" | "button" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            | "label" | "li" | "main" | "nav" | "p" | "section" | "span" | "summary" => tag,
            _ => "div",
        };
        let text = safe_label(self.name.as_deref().unwrap_or_default())
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        Ok(BrowserCitation {
            selector: selector.to_owned(),
            markup: format!("<{tag}>{text}</{tag}>"),
            rect,
            diagnostics: Vec::new(),
        })
    }
}

pub(super) fn valid_page(page: &str) -> bool {
    page.len() <= 32
        && page.split_once('-').is_some_and(|(left, right)| {
            !left.is_empty()
                && !right.is_empty()
                && left
                    .bytes()
                    .chain(right.bytes())
                    .all(|b| b.is_ascii_digit())
        })
}

fn valid_ref(reference: &str) -> bool {
    reference.len() <= 48
        && reference
            .strip_prefix('d')
            .and_then(|tail| tail.rsplit_once('-'))
            .is_some_and(|(page, id)| {
                valid_page(page) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
            })
}

fn valid_word(word: &str) -> bool {
    (1..=32).contains(&word.len())
        && word.as_bytes()[0].is_ascii_lowercase()
        && word
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_selector(selector: &str) -> bool {
    !selector.is_empty()
        && selector.len() <= 512
        && selector.split(" > ").count() <= 16
        && selector.split(" > ").all(|part| {
            part.split_once(":nth-of-type(")
                .is_some_and(|(tag, index)| {
                    valid_word(tag)
                        && index
                            .strip_suffix(')')
                            .and_then(|n| n.parse::<u16>().ok())
                            .is_some_and(|index| (1..=257).contains(&index))
                })
        })
}

fn valid_rect(rect: BrowserRect) -> bool {
    rect.x.unsigned_abs() <= 65_536
        && rect.y.unsigned_abs() <= 65_536
        && rect.width <= 65_536
        && rect.height <= 65_536
}

pub(super) fn safe_label(value: &str) -> String {
    let bounded: String = value
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(200)
        .collect();
    let normalized = bounded.to_ascii_lowercase();
    if [
        "password",
        "bearer",
        "cookie",
        "token",
        "secret",
        "authorization",
        "credential",
        "sk-",
        "ghp_",
        "http://",
        "https://",
        "@",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
        || normalized
            .split_whitespace()
            .any(|word| word.len() >= 32 && word.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return String::new();
    }
    bounded.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn private_upload_validates_names_and_aggregate_without_exposing_generic_paths() {
        assert!(matches!(
            Action::upload(
                "d1-2-3".into(),
                vec![BrowserUpload {
                    name: "notes.txt".into(),
                    bytes: vec![1, 2],
                }]
            ),
            Ok(Action::Upload { .. })
        ));
        for name in [
            "../notes",
            "directory/file",
            "directory\\file",
            "\u{202e}name",
        ] {
            assert!(
                Action::upload(
                    "d1-2-3".into(),
                    vec![BrowserUpload {
                        name: name.into(),
                        bytes: vec![1]
                    }]
                )
                .is_err()
            );
        }
        assert!(
            Action::upload(
                "d1-2-3".into(),
                vec![BrowserUpload {
                    name: "notes.txt".into(),
                    bytes: vec![0; MAX_BROWSER_UPLOAD_BYTES + 1],
                }]
            )
            .is_err()
        );
        assert!(matches!(
            Action::checked(
                BrowserOp::Upload {
                    target: "d1-2-3".into(),
                    paths: vec!["notes.txt".into()],
                },
                "https://example.test"
            ),
            Err(BrowserError::Unimplemented(_))
        ));
    }

    #[test]
    fn cite_reconstructs_safe_markup_and_refuses_page_manufactured_selectors() {
        let picked = |selector| {
            serde_json::from_value::<Picked>(json!({
                "capability": "fixture", "id": "1", "page": "1-2", "selector": selector,
                "tag": "span", "name": "report <b>&", "rect": {"x":0,"y":0,"width":8,"height":4},
            }))
            .unwrap()
        };
        assert_eq!(
            picked("main:nth-of-type(1) > span:nth-of-type(2)")
                .citation()
                .unwrap()
                .markup,
            "<span>report &lt;b&gt;&amp;</span>"
        );
        assert!(picked("input[value=private]").citation().is_err());
        assert_eq!(safe_label(&"a".repeat(64)), "");
        let leaked: RawDiagnostic =
            serde_json::from_value(json!({"kind":"console","seq":1,"code":"cookie value"}))
                .unwrap();
        assert!(leaked.message().is_err());
    }
}
