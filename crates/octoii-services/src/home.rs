//! Ring 3 Synced Home pure-text loader, JSONC overlay, secret scanner & index freeze (RFC-0004 §4).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use octoii_storage::keys::user_file_path;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum lines kept when freezing `MEMORY.md` for agent startup context.
pub const MAX_MEMORY_INDEX_LINES: usize = 150;

/// Maximum UTF-8 byte length kept when freezing `MEMORY.md` for agent startup context.
pub const MAX_MEMORY_INDEX_BYTES: usize = 8 * 1024;

/// A finding emitted when scanning text for suspected plaintext credentials.
///
/// Intentionally stores only line number and credential category, never the raw secret value.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SecretLeakFinding {
    pub line: usize,
    pub kind: &'static str,
}

/// Frozen `MEMORY.md` startup index returned by [`read_frozen_memory_index`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemoryIndex {
    pub content: String,
    pub truncated: bool,
}

/// Errors raised while loading, scanning, or discovering files in `~/.octoii/`.
#[derive(Debug, Error)]
pub enum SyncedHomeError {
    #[error("suspected plaintext secret(s) detected: {}", format_findings(.0))]
    PlaintextSecretDetected(Vec<SecretLeakFinding>),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },

    #[error("refused symlink escaping synced home directory: {path}")]
    SymlinkEscape { path: PathBuf },

    #[error("unsafe synced home relative path: {path}")]
    InvalidRelativePath { path: String },
}

fn format_findings(findings: &[SecretLeakFinding]) -> String {
    findings
        .iter()
        .map(|f| format!("line {} ({})", f.line, f.kind))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas before `}` or `]`
/// from JSONC input while leaving string literals (including `\"`, `\\`, and URLs like `https://`)
/// intact.
pub fn strip_jsonc(input: &str) -> String {
    let without_comments = strip_jsonc_comments(input);
    strip_trailing_commas(&without_comments)
}

fn strip_jsonc_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }

        if ch == '/' {
            let rest = &input[idx..];
            if rest.starts_with("//") {
                chars.next(); // consume second '/'
                for (_, c) in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
                continue;
            }
            if rest.starts_with("/*") {
                chars.next(); // consume '*'
                let mut prev_star = false;
                for (_, c) in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                    }
                    if prev_star && c == '/' {
                        break;
                    }
                    prev_star = c == '*';
                }
                continue;
            }
        }

        out.push(ch);
    }

    out
}

fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }

        if ch == ',' {
            let rest = &input[idx + ch.len_utf8()..];
            if let Some(next_non_ws) = rest.chars().find(|c| !c.is_ascii_whitespace())
                && (next_non_ws == '}' || next_non_ws == ']')
            {
                continue;
            }
        }

        out.push(ch);
    }

    out
}

/// Recursively merges `overlay` onto `base`.
///
/// JSON Objects are merged key-by-key recursively; any non-Object value directly replaces `base`.
pub fn merge_json_overlay(base: serde_json::Value, overlay: serde_json::Value) -> serde_json::Value {
    match (base, overlay) {
        (serde_json::Value::Object(mut base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, overlay_val) in overlay_map {
                let merged = match base_map.remove(&key) {
                    Some(existing) => merge_json_overlay(existing, overlay_val),
                    None => overlay_val,
                };
                base_map.insert(key, merged);
            }
            serde_json::Value::Object(base_map)
        }
        (_, overlay_val) => overlay_val,
    }
}

/// Loads `octoii_root/home/octoii.jsonc` (defaulting to `{}` if absent) and overlays
/// `octoii_root/local.jsonc` if present.
///
/// Runs [`scan_plaintext_secrets`] on raw config text prior to parsing and refuses to load if
/// suspected plaintext credentials are present.
pub fn load_merged_config(octoii_root: &Path) -> Result<serde_json::Value, SyncedHomeError> {
    let home_cfg_path = octoii_root.join("home").join("octoii.jsonc");
    let base = load_jsonc_file_if_present(&home_cfg_path)?
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));

    let local_cfg_path = octoii_root.join("local.jsonc");
    if let Some(overlay) = load_jsonc_file_if_present(&local_cfg_path)? {
        Ok(merge_json_overlay(base, overlay))
    } else {
        Ok(base)
    }
}

fn load_jsonc_file_if_present(path: &Path) -> Result<Option<serde_json::Value>, SyncedHomeError> {
    let raw = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(SyncedHomeError::Io(err)),
    };

    let findings = scan_plaintext_secrets(&raw);
    if !findings.is_empty() {
        return Err(SyncedHomeError::PlaintextSecretDetected(findings));
    }

    let stripped = strip_jsonc(&raw);
    let value = serde_json::from_str(&stripped).map_err(|source| SyncedHomeError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(Some(value))
}

/// Scans text line-by-line for common plaintext secret formats without capturing raw secret bytes.
pub fn scan_plaintext_secrets(text: &str) -> Vec<SecretLeakFinding> {
    let mut findings = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        scan_line_for_secrets(idx + 1, line, &mut findings);
    }
    findings
}

fn scan_line_for_secrets(line_num: usize, line: &str, findings: &mut Vec<SecretLeakFinding>) {
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if let Some((end, kind)) = match_secret_at(line, bytes, i) {
            findings.push(SecretLeakFinding {
                line: line_num,
                kind,
            });
            i = end;
            continue;
        }
        i += 1;
    }

    if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
        findings.push(SecretLeakFinding {
            line: line_num,
            kind: "pem_private_key",
        });
    }
}

fn has_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !is_ident_byte(bytes[idx - 1])
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_inside_template_braces(line: &str, start: usize, end: usize) -> bool {
    let prefix = &line[..start];
    let suffix = &line[end..];
    if let Some(open_pos) = prefix.rfind("${") {
        let between = &prefix[open_pos + 2..];
        if !between.contains('}') && suffix.contains('}') {
            return true;
        }
    }
    false
}

fn count_while(bytes: &[u8], start: usize, pred: impl Fn(u8) -> bool) -> usize {
    let mut end = start;
    while end < bytes.len() && pred(bytes[end]) {
        end += 1;
    }
    end
}

fn match_secret_at(line: &str, bytes: &[u8], idx: usize) -> Option<(usize, &'static str)> {
    if !has_token_boundary_before(bytes, idx) {
        return None;
    }

    let rest = &bytes[idx..];

    // 1. OpenAI / Anthropic style: sk- followed by >= 20 [A-Za-z0-9_-]
    if rest.starts_with(b"sk-") {
        let body_start = idx + 3;
        let end = count_while(bytes, body_start, |b| {
            b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
        });
        let body_len = end - body_start;
        if body_len >= 20 && !is_inside_template_braces(line, idx, end) {
            let token_lower = line[idx..end].to_ascii_lowercase();
            if !token_lower.starts_with("sk-placeholder") && !token_lower.contains("placeholder") {
                return Some((end, "sk_api_key"));
            }
        }
        return None;
    }

    // 2. GitHub token: ghp_ / gho_ / github_pat_ followed by >= 20 [A-Za-z0-9_]
    for prefix in [b"github_pat_".as_slice(), b"ghp_", b"gho_"] {
        if rest.starts_with(prefix) {
            let body_start = idx + prefix.len();
            let end = count_while(bytes, body_start, |b| b.is_ascii_alphanumeric() || b == b'_');
            if end - body_start >= 20 && !is_inside_template_braces(line, idx, end) {
                return Some((end, "github_token"));
            }
            return None;
        }
    }

    // 3. AWS Access Key ID: AKIA followed by 16 uppercase alphanumeric chars
    if rest.starts_with(b"AKIA") {
        let body_start = idx + 4;
        let end = count_while(bytes, body_start, |b| {
            b.is_ascii_uppercase() || b.is_ascii_digit()
        });
        let after_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if end - body_start == 16 && after_ok && !is_inside_template_braces(line, idx, end) {
            return Some((end, "aws_access_key"));
        }
        return None;
    }

    // 4. Slack Bot/User Token: xoxb- / xoxp- followed by >= 20 [A-Za-z0-9-]
    for prefix in [b"xoxb-".as_slice(), b"xoxp-"] {
        if rest.starts_with(prefix) {
            let body_start = idx + prefix.len();
            let end = count_while(bytes, body_start, |b| b.is_ascii_alphanumeric() || b == b'-');
            if end - body_start >= 20 && !is_inside_template_braces(line, idx, end) {
                return Some((end, "slack_token"));
            }
            return None;
        }
    }

    None
}

/// Reads and freezes `home_dir/MEMORY.md` up to [`MAX_MEMORY_INDEX_LINES`] lines and
/// [`MAX_MEMORY_INDEX_BYTES`] bytes (safe UTF-8 char boundary truncation).
///
/// Returns `Ok(None)` if `MEMORY.md` does not exist, and rejects symlinks escaping `home_dir`.
pub fn read_frozen_memory_index(home_dir: &Path) -> Result<Option<MemoryIndex>, SyncedHomeError> {
    let memory_path = home_dir.join("MEMORY.md");
    match fs::symlink_metadata(&memory_path) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(SyncedHomeError::Io(err)),
    }

    ensure_inside_home(home_dir, &memory_path)?;
    let raw = fs::read_to_string(&memory_path)?;
    Ok(Some(freeze_memory_text(&raw)))
}

fn freeze_memory_text(raw: &str) -> MemoryIndex {
    let mut end = raw.len();
    let mut truncated = false;

    let mut newline_count = 0usize;
    for (idx, _) in raw.match_indices('\n') {
        newline_count += 1;
        if newline_count == MAX_MEMORY_INDEX_LINES {
            if idx + 1 < raw.len() {
                end = idx + 1;
                truncated = true;
            }
            break;
        }
    }

    if end > MAX_MEMORY_INDEX_BYTES {
        end = MAX_MEMORY_INDEX_BYTES;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        truncated = true;
    }

    MemoryIndex {
        content: raw[..end].to_string(),
        truncated,
    }
}

/// Discovers `skills/<name>/SKILL.md` entries under `home_dir`, validates each relative path via
/// [`octoii_storage::keys::user_file_path`], and returns them sorted lexicographically.
pub fn list_skill_paths(home_dir: &Path) -> Result<Vec<String>, SyncedHomeError> {
    let skills_root = home_dir.join("skills");
    match fs::symlink_metadata(&skills_root) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(SyncedHomeError::Io(err)),
    }
    ensure_inside_home(home_dir, &skills_root)?;

    let mut results = Vec::new();
    for entry in fs::read_dir(&skills_root)? {
        let entry = entry?;
        let dir_path = entry.path();
        ensure_inside_home(home_dir, &dir_path)?;
        if !fs::metadata(&dir_path)?.is_dir() {
            continue;
        }

        let Some(skill_name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(SyncedHomeError::InvalidRelativePath {
                path: entry.file_name().to_string_lossy().into_owned(),
            });
        };

        let skill_md = dir_path.join("SKILL.md");
        match fs::symlink_metadata(&skill_md) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(SyncedHomeError::Io(err)),
        }
        ensure_inside_home(home_dir, &skill_md)?;
        if !fs::metadata(&skill_md)?.is_file() {
            continue;
        }

        let rel = format!("skills/{skill_name}/SKILL.md");
        if !user_file_path(&rel) {
            return Err(SyncedHomeError::InvalidRelativePath { path: rel });
        }
        results.push(rel);
    }

    results.sort();
    Ok(results)
}

/// Discovers `memory/<topic>.md` entries under `home_dir`, validates each relative path via
/// [`octoii_storage::keys::user_file_path`], and returns them sorted lexicographically.
pub fn list_memory_topics(home_dir: &Path) -> Result<Vec<String>, SyncedHomeError> {
    let memory_root = home_dir.join("memory");
    match fs::symlink_metadata(&memory_root) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(SyncedHomeError::Io(err)),
    }
    ensure_inside_home(home_dir, &memory_root)?;

    let mut results = Vec::new();
    collect_memory_topics(home_dir, &memory_root, "memory", &mut results)?;
    results.sort();
    Ok(results)
}

fn collect_memory_topics(
    home_dir: &Path,
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<String>,
) -> Result<(), SyncedHomeError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        ensure_inside_home(home_dir, &path)?;

        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(SyncedHomeError::InvalidRelativePath {
                path: entry.file_name().to_string_lossy().into_owned(),
            });
        };
        let rel = format!("{rel_prefix}/{name}");

        let meta = fs::metadata(&path)?;
        if meta.is_dir() {
            collect_memory_topics(home_dir, &path, &rel, out)?;
            continue;
        }

        if meta.is_file() && Path::new(&name).extension().is_some_and(|e| e == "md") {
            if !user_file_path(&rel) {
                return Err(SyncedHomeError::InvalidRelativePath { path: rel });
            }
            out.push(rel);
        }
    }
    Ok(())
}

fn ensure_inside_home(home_dir: &Path, target: &Path) -> Result<(), SyncedHomeError> {
    let canon_home = fs::canonicalize(home_dir)?;
    let meta = fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() {
        let canon_target =
            fs::canonicalize(target).map_err(|_| SyncedHomeError::SymlinkEscape {
                path: target.to_path_buf(),
            })?;
        if !canon_target.starts_with(&canon_home) {
            return Err(SyncedHomeError::SymlinkEscape {
                path: target.to_path_buf(),
            });
        }
        return Ok(());
    }

    let canon_target = fs::canonicalize(target)?;
    if !canon_target.starts_with(&canon_home) {
        return Err(SyncedHomeError::SymlinkEscape {
            path: target.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_preserves_urls() {
        let raw = r#"{
            // top-level line comment
            "endpoint": "https://api.example.com/v1/*not-comment*/path",
            "escaped": "quote:\" and slash:\\ // still inside string, ]",
            /* multi-line
               block comment */
            "arr": [1, 2, /* trailing */ ],
            "nested": {
                "enabled": true, // trailing comma before brace
            },
        }"#;

        let stripped = strip_jsonc(raw);
        let parsed: serde_json::Value =
            serde_json::from_str(&stripped).expect("stripped JSONC should parse");

        assert_eq!(
            parsed["endpoint"],
            json!("https://api.example.com/v1/*not-comment*/path")
        );
        assert_eq!(
            parsed["escaped"],
            json!("quote:\" and slash:\\ // still inside string, ]")
        );
        assert_eq!(parsed["arr"], json!([1, 2]));
        assert_eq!(parsed["nested"]["enabled"], json!(true));
    }

    #[test]
    fn load_merged_config_overlays_local_jsonc_deeply() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join("home")).expect("create home");

        fs::write(
            dir.path().join("home/octoii.jsonc"),
            r#"{
                // Synced defaults
                "proxy": { "url": "https://sync.example.com", "timeout_ms": 5000 },
                "mcp": { "github": { "enabled": true }, "slack": { "enabled": false } },
                "tags": ["base"],
            }"#,
        )
        .expect("write home octoii.jsonc");

        fs::write(
            dir.path().join("local.jsonc"),
            r#"{
                // Machine-local overrides
                "proxy": { "url": "http://127.0.0.1:7890" },
                "mcp": { "slack": { "enabled": true } },
                "tags": ["local"],
            }"#,
        )
        .expect("write local.jsonc");

        let merged = load_merged_config(dir.path()).expect("merged config");
        assert_eq!(
            merged,
            json!({
                "proxy": { "url": "http://127.0.0.1:7890", "timeout_ms": 5000 },
                "mcp": { "github": { "enabled": true }, "slack": { "enabled": true } },
                "tags": ["local"]
            })
        );
    }

    #[test]
    fn load_merged_config_defaults_to_empty_when_missing() {
        let dir = TempDir::new().expect("tempdir");
        let merged = load_merged_config(dir.path()).expect("missing files default to {}");
        assert_eq!(merged, json!({}));
    }

    #[test]
    fn plaintext_secret_scanner_flags_all_five_classes_without_leaking_values() {
        let sk_secret = "sk-proj-abcdefghijklmnopqrstuvwxyz012345";
        let gh_secret = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456";
        let pat_secret = "github_pat_ABCDEFGHIJKLMNOPQRSTUVWXYZ1234";
        let aws_secret = "AKIAIOSFODNN7EXAMPLE";
        let slack_secret = "xoxb-123456789012-123456789012-abcdefghijkl";
        let pem_secret = "-----BEGIN RSA PRIVATE KEY-----";

        let doc = format!(
            concat!(
                "// line 1 placeholder sk-placeholder-0000000000000000000000 is allowed\n",
                "// line 2 template ${{sk-abcdefghijklmnopqrstuvwxyz01}} is allowed\n",
                "task-abcdefghijklmnopqrstuvwxyz0123456789\n",
                "openai = \"{sk_secret}\"\n",
                "github = \"{gh_secret}\"\n",
                "github_pat = \"{pat_secret}\"\n",
                "aws = \"{aws_secret}\"\n",
                "slack = \"{slack_secret}\"\n",
                "key = \"{pem_secret}\"\n",
            ),
            sk_secret = sk_secret,
            gh_secret = gh_secret,
            pat_secret = pat_secret,
            aws_secret = aws_secret,
            slack_secret = slack_secret,
            pem_secret = pem_secret,
        );

        let findings = scan_plaintext_secrets(&doc);
        assert_eq!(
            findings,
            vec![
                SecretLeakFinding {
                    line: 4,
                    kind: "sk_api_key",
                },
                SecretLeakFinding {
                    line: 5,
                    kind: "github_token",
                },
                SecretLeakFinding {
                    line: 6,
                    kind: "github_token",
                },
                SecretLeakFinding {
                    line: 7,
                    kind: "aws_access_key",
                },
                SecretLeakFinding {
                    line: 8,
                    kind: "slack_token",
                },
                SecretLeakFinding {
                    line: 9,
                    kind: "pem_private_key",
                },
            ]
        );

        // Verify load_merged_config rejects plaintext secrets and never echoes raw values in Display/Debug.
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join("home")).expect("create home");
        fs::write(
            dir.path().join("home/octoii.jsonc"),
            format!("{{\"token\": \"{sk_secret}\"}}"),
        )
        .expect("write secret config");

        let err = load_merged_config(dir.path()).expect_err("must reject plaintext secret");
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(!display.contains(sk_secret));
        assert!(!debug.contains(sk_secret));

        // Clean home config + secret in local.jsonc must also be rejected without echoing value.
        fs::write(dir.path().join("home/octoii.jsonc"), "{}").expect("clean home");
        let slack_user_secret = "xoxp-999999999999-888888888888-zzzzzzzzzzzz";
        fs::write(
            dir.path().join("local.jsonc"),
            format!("{{\"slack\": \"{slack_user_secret}\"}}"),
        )
        .expect("write local secret");
        let local_err =
            load_merged_config(dir.path()).expect_err("must reject plaintext secret in local.jsonc");
        assert!(!local_err.to_string().contains(slack_user_secret));
        assert!(scan_plaintext_secrets("sk-short_1234567890\n-----BEGIN CERTIFICATE-----").is_empty());
    }

    #[test]
    fn memory_index_freezes_at_150_lines_and_8kib_utf8_boundary() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        fs::create_dir_all(&home).expect("create home");

        // Absent MEMORY.md -> Ok(None)
        assert_eq!(read_frozen_memory_index(&home).expect("read absent"), None);

        // Exactly 150 lines, well under 8 KiB -> not truncated
        let exact_150 = (1..=150)
            .map(|n| format!("line-{n}\n"))
            .collect::<String>();
        fs::write(home.join("MEMORY.md"), &exact_150).expect("write 150 lines");
        let idx = read_frozen_memory_index(&home)
            .expect("read 150")
            .expect("some");
        assert!(!idx.truncated);
        assert_eq!(idx.content, exact_150);

        // 160 lines -> truncated to 150 lines
        let over_lines = (1..=160)
            .map(|n| format!("line-{n}\n"))
            .collect::<String>();
        fs::write(home.join("MEMORY.md"), &over_lines).expect("write 160 lines");
        let idx = read_frozen_memory_index(&home)
            .expect("read 160")
            .expect("some");
        assert!(idx.truncated);
        assert_eq!(idx.content.lines().count(), MAX_MEMORY_INDEX_LINES);

        // Single line > 8 KiB containing 3-byte UTF-8 chars straddling 8192 byte boundary
        let mut utf8_heavy = "a".repeat(MAX_MEMORY_INDEX_BYTES - 1);
        utf8_heavy.push_str("中文字");
        fs::write(home.join("MEMORY.md"), &utf8_heavy).expect("write utf8 heavy");
        let idx = read_frozen_memory_index(&home)
            .expect("read utf8")
            .expect("some");
        assert!(idx.truncated);
        assert!(idx.content.len() <= MAX_MEMORY_INDEX_BYTES);
        assert_eq!(idx.content.len(), MAX_MEMORY_INDEX_BYTES - 1);
    }

    #[cfg(unix)]
    #[test]
    fn memory_index_rejects_symlink_escaping_home_dir() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        fs::create_dir_all(&home).expect("create home");

        let outside = dir.path().join("outside-secret.md");
        fs::write(&outside, "top secret").expect("write outside");

        symlink(&outside, home.join("MEMORY.md")).expect("create escaping symlink");
        let err = read_frozen_memory_index(&home).expect_err("must reject escaping symlink");
        assert!(matches!(err, SyncedHomeError::SymlinkEscape { .. }));
    }

    #[test]
    fn skill_and_memory_topic_discovery_sorts_lexicographically() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        fs::create_dir_all(home.join("skills/zeta")).expect("create skill zeta");
        fs::create_dir_all(home.join("skills/alpha")).expect("create skill alpha");
        fs::create_dir_all(home.join("skills/empty")).expect("create empty skill dir");
        fs::write(home.join("skills/zeta/SKILL.md"), "# Zeta").expect("write zeta");
        fs::write(home.join("skills/alpha/SKILL.md"), "# Alpha").expect("write alpha");

        fs::create_dir_all(home.join("memory/work")).expect("create memory work");
        fs::write(home.join("memory/rust.md"), "# Rust").expect("write rust");
        fs::write(home.join("memory/architecture.md"), "# Arch").expect("write arch");
        fs::write(home.join("memory/work/deploy.md"), "# Deploy").expect("write deploy");
        fs::write(home.join("memory/ignore.txt"), "ignore").expect("write non-md");

        let skills = list_skill_paths(&home).expect("list skills");
        assert_eq!(skills, vec!["skills/alpha/SKILL.md", "skills/zeta/SKILL.md"]);

        let topics = list_memory_topics(&home).expect("list memory topics");
        assert_eq!(
            topics,
            vec![
                "memory/architecture.md",
                "memory/rust.md",
                "memory/work/deploy.md",
            ]
        );
    }
}
