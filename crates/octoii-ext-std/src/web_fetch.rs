use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use reqwest::header::{CONTENT_TYPE, LOCATION};
use scraper::{Html, Node};
use serde::Deserialize;
use serde_json::{Value, json};
use url::{Host, Url};

use crate::tool_result;
use crate::tool_schema::{integer, native, object, text};
use crate::{Error, Result, args};

pub(crate) struct WebFetchTool;
impl Tool for WebFetchTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "web.fetch",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Fetch a public HTTP(S) text resource with validated redirects and a byte limit.",
            object(json!({ "url": text(), "max_bytes": integer() }), &["url"]),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move { Ok(tool_result(fetch(input.call.arguments).await)) })
    }
}

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: u8 = 5;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchArgs {
    url: String,
    max_bytes: Option<usize>,
}

pub(crate) async fn fetch(arguments: Value) -> Result<Value> {
    let input: FetchArgs = args(arguments)?;
    let url = Url::parse(&input.url).map_err(Error::external)?;
    let limit = input
        .max_bytes
        .unwrap_or(MAX_BODY_BYTES)
        .clamp(1, MAX_BODY_BYTES);
    tokio::time::timeout(TIMEOUT, fetch_url(url, limit))
        .await
        .map_err(Error::external)?
}

async fn fetch_url(mut url: Url, limit: usize) -> Result<Value> {
    for hop in 0..=MAX_REDIRECTS {
        let mut client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(TIMEOUT);
        // Pin these validated socket addresses for precisely this origin. A fresh client
        // on every hop prevents redirects or a second DNS lookup from changing the target.
        match checked_host(&url)? {
            Host::Domain(name) => {
                let port = url.port_or_known_default().expect("validated HTTP(S)");
                let addresses: Vec<_> = tokio::net::lookup_host((name, port))
                    .await
                    .map_err(Error::external)?
                    .collect();
                check_addresses(&addresses)?;
                client = client.resolve_to_addrs(name, &addresses);
            }
            Host::Ipv4(_) | Host::Ipv6(_) => {}
        }
        let client = client.build().map_err(Error::external)?;
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(Error::external)?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(Error::invalid("too many HTTP redirects"));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| Error::invalid("HTTP redirect has no Location"))?
                .to_str()
                .map_err(Error::external)?;
            url = redirect_target(&url, location)?;
            continue;
        }
        response = response.error_for_status().map_err(Error::external)?;
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(Error::invalid("HTTP response exceeds the byte limit"));
        }
        let media_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split(';').next())
            .unwrap_or("text/plain")
            .trim()
            .to_ascii_lowercase();
        if !media_type.starts_with("text/")
            && !matches!(
                media_type.as_str(),
                "application/json" | "application/xml" | "application/xhtml+xml"
            )
            && !media_type.ends_with("+json")
        {
            return Err(Error::invalid("HTTP response does not contain text"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(Error::external)? {
            if chunk.len() > limit - body.len() {
                return Err(Error::invalid("HTTP response exceeds the byte limit"));
            }
            body.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&body);
        let text = if matches!(media_type.as_str(), "text/html" | "application/xhtml+xml") {
            markdown(&text, limit)
        } else {
            text.into_owned()
        };
        return Ok(json!({ "url": url.as_str(), "media_type": media_type, "text": text }));
    }
    unreachable!("the last redirect is rejected")
}

fn redirect_target(base: &Url, location: &str) -> Result<Url> {
    let target = base.join(location).map_err(Error::external)?;
    checked_host(&target)?;
    Ok(target)
}

fn checked_host(url: &Url) -> Result<Host<&str>> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::invalid(
            "fetch requires an HTTP(S) URL without credentials",
        ));
    }
    match url.host() {
        Some(host @ Host::Domain(_)) => Ok(host),
        Some(host @ Host::Ipv4(address)) if is_public(address.into()) => Ok(host),
        Some(host @ Host::Ipv6(address)) if is_public(address.into()) => Ok(host),
        _ => Err(Error::invalid("HTTP target is outside the public internet")),
    }
}

fn check_addresses(addresses: &[SocketAddr]) -> Result<()> {
    if addresses.is_empty() || addresses.iter().any(|socket| !is_public(socket.ip())) {
        return Err(Error::invalid(
            "DNS response includes a non-public address or no address",
        ));
    }
    Ok(())
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            a != 0
                && a < 224
                && !address.is_private()
                && !address.is_loopback()
                && !address.is_link_local()
                && !address.is_documentation()
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (198, 18..=19, _)
                )
        }
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public(mapped.into());
            }
            let [a, b, ..] = address.segments();
            matches!(a, 0x2000..=0x3fff)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

fn markdown(source: &str, limit: usize) -> String {
    let document = Html::parse_document(source);
    let mut output = String::new();
    let mut ignored_depth = 0usize;
    for visit in document.tree.root().traverse() {
        use ego_tree::iter::Edge;

        match visit {
            Edge::Open(node) => match node.value() {
                Node::Element(element) => {
                    let name = element.name();
                    if ignored_depth > 0 || hidden_element(name) {
                        ignored_depth += 1;
                    } else {
                        output.push_str(match name {
                            "h1" => "\n\n# ",
                            "h2" => "\n\n## ",
                            "h3" => "\n\n### ",
                            "h4" => "\n\n#### ",
                            "h5" => "\n\n##### ",
                            "h6" => "\n\n###### ",
                            "a" => "",
                            "li" => "\n- ",
                            "p" | "article" | "section" | "div" | "ul" | "ol" => "\n\n",
                            "br" | "tr" => "\n",
                            "td" | "th" => " | ",
                            "pre" => "\n\n```\n",
                            "blockquote" => "\n\n> ",
                            "code" if !inside_pre(node) => "`",
                            "strong" | "b" => "**",
                            "em" | "i" => "*",
                            _ => "",
                        });
                    }
                }
                Node::Text(text) if ignored_depth == 0 => {
                    if inside_pre(node) {
                        output.push_str(text);
                    } else {
                        for word in text.split_inclusive(char::is_whitespace) {
                            output.push_str(word.trim_end());
                            if word.ends_with(char::is_whitespace)
                                && !output.ends_with(char::is_whitespace)
                            {
                                output.push(' ');
                            }
                        }
                    }
                }
                _ => {}
            },
            Edge::Close(node) => {
                if let Node::Element(element) = node.value() {
                    if ignored_depth > 0 {
                        ignored_depth -= 1;
                    } else {
                        output.push_str(match element.name() {
                            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "blockquote" => "\n\n",
                            "pre" => "\n```\n\n",
                            "code" if !inside_pre(node) => "`",
                            "strong" | "b" => "**",
                            "em" | "i" => "*",
                            _ => "",
                        });
                    }
                }
            }
        }
        if output.len() >= limit {
            output.truncate(output.floor_char_boundary(limit));
            break;
        }
    }
    output.trim().to_owned()
}

fn inside_pre(node: ego_tree::NodeRef<'_, Node>) -> bool {
    node.ancestors()
        .take_while(|ancestor| {
            matches!(ancestor.value(), Node::Element(element) if element.name() == "code" || element.name() == "pre")
        })
        .any(|ancestor| matches!(ancestor.value(), Node::Element(element) if element.name() == "pre"))
}

fn hidden_element(name: &str) -> bool {
    matches!(
        name,
        "head" | "script" | "style" | "template" | "noscript" | "svg" | "iframe" | "nav"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_rejects_non_public_addresses_and_redirects_before_connecting() {
        let origin = Url::parse("https://example.com/docs").unwrap();
        assert_eq!(
            redirect_target(&origin, "/another").unwrap().as_str(),
            "https://example.com/another"
        );
        for target in [
            "http://127.0.0.1",
            "http://10.1.2.3",
            "http://169.254.1.2",
            "http://0.0.0.0",
            "http://[::1]",
            "http://[fd12::1]",
            "http://[fe80::1]",
            "http://[::ffff:192.168.0.1]",
            "file:///tmp/example",
            "https://user:password@example.com",
        ] {
            assert!(redirect_target(&origin, target).is_err(), "{target}");
        }
        let resolved = |address: &str| address.parse::<SocketAddr>().unwrap();
        assert!(check_addresses(&[resolved("8.8.8.8:443")]).is_ok());
        assert!(check_addresses(&[]).is_err());
        assert!(check_addresses(&[resolved("8.8.8.8:443"), resolved("192.168.0.1:443"),]).is_err());
    }

    #[tokio::test]
    async fn rejects_local_initial_url_without_opening_a_socket() {
        let error = fetch(json!({ "url": "http://127.0.0.1" }))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outside the public internet"));
    }

    #[test]
    fn renders_content_without_scripts_styles_or_text_in_the_head() {
        let html = "<title>title</title><h1>Setup</h1><script>bad</script><p>Use <b>Rust</b> &amp; cargo.</p><style>bad</style>";
        assert_eq!(markdown(html, 4096), "# Setup\n\n\n\nUse **Rust** & cargo.");
        assert_eq!(markdown("<p>日本語</p>", 3), "");
    }
}
