//! Native, read-only presentation of daemon-authorized preview documents.

use octara::{El, prelude::Styled};
use octara_modules::webview::{
    self, NavigationDecision, WebViewProfile, WebViewProps, WebViewSandboxPolicy,
};

/// Renders the UTF-8 document returned by the daemon after preview authorization
/// and digest verification.
pub(super) fn view(document: &str) -> El {
    let policy = WebViewSandboxPolicy::restrict_to(std::iter::empty::<&str>())
        .expect("an empty WebView origin allowlist is valid");
    webview::view(
        WebViewProps::html(inline_document(document))
            .profile(WebViewProfile::Ephemeral)
            .sandbox(policy)
            .on_navigation(|request| {
                // The sandbox permits only Octara's registered inline document URLs.
                if request.main_frame && !request.new_window {
                    NavigationDecision::Allow
                } else {
                    NavigationDecision::Cancel
                }
            }),
    )
    .grow(1.)
    .basis(0)
    .min_width(0)
    .min_height(0)
}

fn inline_document(document: &str) -> String {
    // Octara adds the doctype and its own CSP before this HTML. The second
    // policy also excludes subresources from the private inline origin.
    let mut html = String::from(concat!(
        "<meta charset=\"utf-8\">",
        "<meta http-equiv=\"Content-Security-Policy\" ",
        "content=\"default-src 'none'; base-uri 'none'; form-action 'none'\">",
        "<meta name=\"color-scheme\" content=\"light dark\">",
        // The parser strips the first newline after <pre>.
        "<pre>\n",
    ));
    html.reserve(document.len());
    for character in document.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '\r' => html.push_str("&#13;"),
            _ => html.push(character),
        }
    }
    html.push_str("</pre>");
    html
}

#[cfg(test)]
mod tests {
    use super::inline_document;

    #[test]
    fn preview_markup_and_entities_stay_literal() {
        let html = inline_document("\n</pre><script>人 & &lt;</script>\r\n");
        assert!(html.ends_with(concat!(
            "<pre>\n\n&lt;/pre&gt;&lt;script&gt;人 &amp; &amp;lt;&lt;/script&gt;",
            "&#13;\n</pre>"
        )));
    }
}
