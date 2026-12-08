//! Bounded read-only JSONC parsing with diagnostics that omit source text.

use std::{cell::Cell, collections::BTreeSet, fmt};

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::config::{MAX_CONFIG_BYTES, OctoiiConfig, SecretRef, ValidationError};

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ConfigErrorKind {
    #[error("configuration exceeds the byte limit")]
    TooLarge,
    #[error("configuration must be UTF-8")]
    Encoding,
    #[error("invalid JSONC syntax")]
    Syntax,
    #[error("duplicate JSON object key")]
    DuplicateKey,
    #[error("possible plaintext credential; use a secret reference")]
    PlaintextSecret,
    #[error("invalid configuration field or value")]
    InvalidConfig,
    #[error(transparent)]
    Validation(#[from] ValidationError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{kind} at {line}:{column}")]
pub struct ConfigError {
    pub kind: ConfigErrorKind,
    /// One-based source line.
    pub line: usize,
    /// One-based UTF-8 byte column.
    pub column: usize,
}

impl ConfigError {
    fn at(kind: ConfigErrorKind, input: &[u8], offset: usize) -> Self {
        let prefix = &input[..offset];
        let line = prefix.iter().filter(|&&byte| byte == b'\n').count() + 1;
        let column = prefix
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(offset + 1, |newline| offset - newline);
        Self { kind, line, column }
    }

    fn serde(kind: ConfigErrorKind, error: &serde_json::Error) -> Self {
        Self {
            kind,
            line: error.line().max(1),
            column: error.column().max(1),
        }
    }
}

pub fn parse_jsonc(input: impl AsRef<[u8]>) -> Result<OctoiiConfig, ConfigError> {
    let input = input.as_ref();
    if input.len() > MAX_CONFIG_BYTES {
        return Err(ConfigError::at(
            ConfigErrorKind::TooLarge,
            input,
            MAX_CONFIG_BYTES,
        ));
    }
    std::str::from_utf8(input)
        .map_err(|error| ConfigError::at(ConfigErrorKind::Encoding, input, error.valid_up_to()))?;
    let normalized = normalize(input)?;
    let kind = Cell::new(None);
    let mut deserializer = serde_json::Deserializer::from_slice(&normalized);
    let checked = CheckValue {
        kind: &kind,
        position: Position::Root,
        require_secret_ref: false,
        secret_option: None,
    };
    checked
        .deserialize(&mut deserializer)
        .and_then(|()| deserializer.end())
        .map_err(|error| {
            ConfigError::serde(kind.get().unwrap_or(ConfigErrorKind::Syntax), &error)
        })?;

    let config: OctoiiConfig = serde_json::from_slice(&normalized)
        .map_err(|error| ConfigError::serde(ConfigErrorKind::InvalidConfig, &error))?;
    config
        .validate()
        .map_err(|error| ConfigError::at(error.into(), input, 0))?;
    Ok(config)
}

/// Replace comments and trailing commas with whitespace at the original byte offsets.
fn normalize(input: &[u8]) -> Result<Vec<u8>, ConfigError> {
    let mut result = input.to_vec();
    let mut index = 0;
    while index < input.len() {
        match input[index..] {
            [b'"', ..] => index = string_end(input, index),
            [b'/', b'/', ..] => {
                let end = input[index..]
                    .iter()
                    .position(|&byte| matches!(byte, b'\n' | b'\r'))
                    .map_or(input.len(), |offset| index + offset);
                result[index..end].fill(b' ');
                index = end;
            }
            [b'/', b'*', ..] => {
                let Some(length) = input[index + 2..].windows(2).position(|pair| pair == b"*/")
                else {
                    return Err(ConfigError::at(ConfigErrorKind::Syntax, input, index));
                };
                let end = index + 2 + length + 2;
                for byte in &mut result[index..end] {
                    if !matches!(byte, b'\n' | b'\r') {
                        *byte = b' ';
                    }
                }
                index = end;
            }
            _ => index += 1,
        }
    }

    let mut previous = None;
    index = 0;
    while index < result.len() {
        let byte = result[index];
        if byte == b'"' {
            index = string_end(&result, index);
        } else {
            if byte == b','
                && matches!(previous, Some(ch) if !matches!(ch, b'{' | b'[' | b','))
                && matches!(
                    result[index + 1..]
                        .iter()
                        .copied()
                        .find(|ch| !json_space(*ch)),
                    Some(b'}' | b']')
                )
            {
                result[index] = b' ';
            }
            index += 1;
        }
        if !json_space(byte) {
            previous = Some(byte);
        }
    }
    Ok(result)
}

fn string_end(input: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while let Some(byte) = input.get(index) {
        index += 1;
        match byte {
            b'"' => break,
            b'\\' => index = (index + 1).min(input.len()),
            _ => {}
        }
    }
    index
}

fn json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

#[derive(Clone, Copy)]
struct CheckValue<'a> {
    kind: &'a Cell<Option<ConfigErrorKind>>,
    position: Position,
    require_secret_ref: bool,
    secret_option: Option<&'a Cell<bool>>,
}

#[derive(Clone, Copy)]
enum Position {
    Root,
    Mcp,
    Server,
    SecretFields,
    Other,
}

impl Position {
    fn member(self, key: &str) -> Self {
        match (self, key) {
            (Self::Root, "mcp") => Self::Mcp,
            (Self::Mcp, _) => Self::Server,
            (Self::Server, "env" | "headers") => Self::SecretFields,
            _ => Self::Other,
        }
    }
}

impl CheckValue<'_> {
    fn fail<E: de::Error>(self, kind: ConfigErrorKind) -> E {
        self.kind.set(Some(kind));
        E::custom(kind)
    }
}

impl<'de> DeserializeSeed<'de> for CheckValue<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for CheckValue<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        if probable_secret(value) || self.require_secret_ref && value.parse::<SecretRef>().is_err()
        {
            return Err(self.fail(ConfigErrorKind::PlaintextSecret));
        }
        if let Some(option) = self.secret_option {
            option.set(value.starts_with("--") && secret_field(value));
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if probable_secret(&key) {
                return Err(self.fail(ConfigErrorKind::PlaintextSecret));
            }
            let context = Self {
                position: self.position.member(&key),
                require_secret_ref: matches!(self.position, Position::SecretFields)
                    || secret_field(&key),
                secret_option: None,
                ..self
            };
            if !keys.insert(key) {
                return Err(self.fail(ConfigErrorKind::DuplicateKey));
            }
            map.next_value_seed(context)?;
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let pending_option = Cell::new(false);
        loop {
            let item = CheckValue {
                position: Position::Other,
                require_secret_ref: pending_option.replace(false) || self.require_secret_ref,
                secret_option: Some(&pending_option),
                kind: self.kind,
            };
            if seq.next_element_seed(item)?.is_none() {
                return Ok(());
            }
        }
    }
}

fn secret_field(name: &str) -> bool {
    let name = name.trim_start_matches('-');
    if name.len() > 128
        || !name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return false;
    }
    let name = name.to_ascii_lowercase().replace('-', "_");
    matches!(
        name.as_str(),
        "authorization"
            | "proxy_authorization"
            | "password"
            | "passwd"
            | "passphrase"
            | "private_key"
            | "privatekey"
            | "api_key"
            | "apikey"
            | "access_token"
            | "accesstoken"
            | "refresh_token"
            | "refreshtoken"
            | "client_secret"
            | "clientsecret"
            | "auth_token"
            | "bearer_token"
            | "secret"
            | "token"
    ) || [
        "_token",
        "_password",
        "_api_key",
        "_client_secret",
        "_private_key",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

fn probable_secret(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(reference) = trimmed.parse::<SecretRef>() {
        return known_token(reference.key());
    }
    if trimmed.contains("-----BEGIN ") && trimmed.contains("PRIVATE KEY-----") {
        return true;
    }
    if let Some((scheme, credential)) = trimmed.split_once(char::is_whitespace)
        && (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic"))
        && credential.trim().len() >= 8
        && !credential.trim().contains(char::is_whitespace)
    {
        return true;
    }
    if let Some((field, content)) = trimmed.split_once('=')
        && secret_field(field)
        && content.parse::<SecretRef>().is_err()
    {
        return true;
    }
    if let Some((_, authority)) = trimmed.split_once("://")
        && let Some((userinfo, _)) = authority
            .split(['/', '?', '#'])
            .next()
            .and_then(|part| part.rsplit_once('@'))
        && !userinfo.is_empty()
    {
        return true;
    }
    if trimmed.contains("://")
        && url::Url::parse(trimmed).is_ok_and(|url| {
            url.query_pairs().any(|(name, value)| {
                secret_field(&name) && !value.is_empty() && value.parse::<SecretRef>().is_err()
            })
        })
    {
        return true;
    }
    trimmed
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-' | '.'))
        .any(known_token)
}

fn known_token(value: &str) -> bool {
    if value.split('.').any(known_token_prefix) {
        return true;
    }
    if !value.starts_with("eyJ") {
        return false;
    }
    let mut parts = value.split('.');
    parts
        .by_ref()
        .take(3)
        .filter(|part| part.len() >= 8)
        .count()
        == 3
        && parts.next().is_none()
}

fn known_token_prefix(value: &str) -> bool {
    [
        ("sk-", 16),
        ("sk_live_", 12),
        ("rk_live_", 12),
        ("github_pat_", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghs_", 16),
        ("ghu_", 16),
        ("ghr_", 16),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("AIza", 24),
    ]
    .into_iter()
    .any(|(prefix, length)| {
        value.strip_prefix(prefix).is_some_and(|body| {
            body.len() >= length
                && body
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
    }) || value.len() == 20
        && (value.starts_with("AKIA") || value.starts_with("ASIA"))
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{McpSandbox, McpServer};

    #[test]
    fn comments_trailing_commas_and_quoted_markers_are_distinct() {
        let raw = r#"{
            "$schema":"./schemas/octoii.schema.json",
            "version":1, // configuration version
            /* 注释 */ "mcp":{
                "local":{"transport":"stdio","command":"tool","args":["\"// literal","/* literal */",],},
                "remote":{"transport":"streamable_http","url":"https://example.test/mcp",
                          "headers":{"Authorization":"secret-ref:server_token",},},
            },
        }"#;
        let config = parse_jsonc(raw).unwrap();
        let McpServer::Stdio {
            args,
            sandbox,
            enabled,
            ..
        } = &config.mcp[&"local".parse().unwrap()]
        else {
            panic!("expected stdio server");
        };
        assert_eq!(args, &["\"// literal", "/* literal */"]);
        assert_eq!(*sandbox, McpSandbox::default());
        assert!(*enabled);
        let McpServer::StreamableHttp { headers, .. } = &config.mcp[&"remote".parse().unwrap()]
        else {
            panic!("expected HTTP server");
        };
        assert_eq!(headers["Authorization"].key(), "server_token");
    }

    #[test]
    fn invalid_jsonc_stays_invalid_and_coordinates_match_source() {
        for source in [
            r#"{"version":1,,"triggers":[]}"#,
            r#"{"version":1,"triggers":[,]}"#,
            r#"{"version":1,"policy":{,}}"#,
            r#"{"version":1} {"version":1}"#,
            r#"{'version':1}"#,
        ] {
            assert_eq!(
                parse_jsonc(source).unwrap_err().kind,
                ConfigErrorKind::Syntax
            );
        }
        let source = "{\n/* 多 */ \"version\":@\n}";
        let error = parse_jsonc(source).unwrap_err();
        assert_eq!(error.kind, ConfigErrorKind::Syntax);
        assert_eq!(
            (error.line, error.column),
            (2, "/* 多 */ \"version\":@".len())
        );
        let unfinished = parse_jsonc("{\n    /* never closed").unwrap_err();
        assert_eq!(
            (unfinished.kind, unfinished.line, unfinished.column),
            (ConfigErrorKind::Syntax, 2, 5)
        );
        let bad_utf8 = parse_jsonc(b"{\n \xff").unwrap_err();
        assert_eq!(
            (bad_utf8.kind, bad_utf8.line, bad_utf8.column),
            (ConfigErrorKind::Encoding, 2, 2)
        );
        assert_eq!(
            parse_jsonc(vec![b' '; MAX_CONFIG_BYTES + 1])
                .unwrap_err()
                .kind,
            ConfigErrorKind::TooLarge
        );
    }

    #[test]
    fn duplicate_and_unknown_keys_are_rejected_without_echoing_input() {
        let source = r#"{
            "version":1,
            "mcp":{"tool":{"transport":"stdio","command":"tool","env":{"secretish":"secret-ref:a","\u0073ecretish":"secret-ref:b"}}}
        }"#;
        let error = parse_jsonc(source).unwrap_err();
        assert_eq!(error.kind, ConfigErrorKind::DuplicateKey);
        assert_eq!(error.line, 3);
        assert!(!format!("{error:?} {error}").contains("secretish"));
        let unknown = r#"{
            "version":1, /* 注 */
            "mcp":{"remote":{"transport":"streamable_http","url":"https://example.test","surprise":"sentinel-value"}}
        }"#;
        let error = parse_jsonc(unknown).unwrap_err();
        assert_eq!(error.kind, ConfigErrorKind::InvalidConfig);
        assert_eq!(error.line, 3);
        assert!(!format!("{error:?} {error}").contains("sentinel"));
        assert_eq!(
            parse_jsonc(r#"{"version":2}"#).unwrap_err().kind,
            ConfigErrorKind::Validation(ValidationError::Version)
        );
    }

    #[test]
    fn cleartext_credentials_are_rejected_anywhere_with_safe_diagnostics() {
        let disguised = r#""\u0067hp_0000000000000000000000""#;
        let cases = [
            r#"{"version":1,"mcp":{"x":{"transport":"stdio","command":"tool","env":{"CUSTOM":"sentinel-value"}}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"streamable_http","url":"https://example.test","headers":{"X-Custom":"sentinel-value"}}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"streamable_http","url":"https://example.test/mcp?access_token=sentinel-value"}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"streamable_http","url":"https://alice:sentinel-value@example.test/mcp"}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"stdio","command":"tool","args":["--api-key=sentinel-value"]}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"stdio","command":"tool","args":["--api-key","sentinel-value"]}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"stdio","command":"tool","apiKey":"sentinel-value"}}}"#.to_owned(),
            r#"{"version":1,"mcp":{"x":{"transport":"stdio","command":"tool","env":{"CUSTOM":"secret-ref:ghp_0000000000000000000000"}}}}"#.to_owned(),
            format!(r#"{{"version":1,"triggers":[{{"id":"fixture","on":"proc.done","proc":{{"kind":"agent","profile":"review","prompt":{disguised}}}}}]}}"#),
        ];
        for source in cases {
            let error = parse_jsonc(source).unwrap_err();
            assert_eq!(error.kind, ConfigErrorKind::PlaintextSecret);
            let diagnostic = format!("{error:?} {error}");
            for fragment in ["sentinel-value", "ghp_", "example.test", "access_token"] {
                assert!(!diagnostic.contains(fragment));
            }
        }
    }

    #[test]
    fn removed_shortcuts_are_rejected_as_unknown_config() {
        for source in [
            r#"{"version":1,"shortcuts":[]}"#,
            r#"{"version":1,"shortcuts":null}"#,
            r#"{"version":1,"\u0073hortcuts":[{"chord":"ctrl+a","tool":"proc.list"}]}"#,
        ] {
            assert_eq!(
                parse_jsonc(source).unwrap_err().kind,
                ConfigErrorKind::InvalidConfig
            );
        }
    }
}
