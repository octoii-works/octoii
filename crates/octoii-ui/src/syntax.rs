//! Presentation lexer for source text. Tokens borrow unchanged slices of the input.

use octara::{
    prelude::ColorToken,
    view::{Rich, Span, rich},
};
use octara_markdown::CodeHighlighter;

use crate::theme::{DIFF_ADDED, DIFF_REMOVED, SKILL};

pub(crate) const HIGHLIGHT_BYTE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Language {
    Plain,
    Rust,
    TypeScript,
    JavaScript,
    Json,
    Shell,
    Toml,
    Python,
    Diff,
}

impl Language {
    pub(super) fn from_fence(info: &str) -> Self {
        let name = info.split_whitespace().next().unwrap_or_default();
        Self::from_name(name)
    }

    pub(super) fn from_path(path: &str) -> Self {
        let name = path.rsplit('/').next().unwrap_or(path);
        match name {
            ".bashrc" | ".bash_profile" | ".zshrc" | ".zprofile" => Self::Shell,
            "Cargo.lock" | "Pipfile" => Self::Toml,
            _ => name
                .rsplit_once('.')
                .map_or(Self::Plain, |(_, ext)| Self::from_name(ext)),
        }
    }

    fn from_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "rs" | "rust" => Self::Rust,
            "ts" | "tsx" | "mts" | "cts" | "typescript" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" | "javascript" => Self::JavaScript,
            "json" => Self::Json,
            "sh" | "bash" | "zsh" | "fish" | "ksh" | "shell" | "shellscript" => Self::Shell,
            "toml" => Self::Toml,
            "py" | "pyi" | "python" | "python3" => Self::Python,
            "diff" | "patch" => Self::Diff,
            _ => Self::Plain,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Plain,
    Keyword,
    Control,
    Type,
    Function,
    Name,
    String,
    Number,
    Operator,
    Comment,
    Added,
    Removed,
}

impl Kind {
    fn paint(self, rich: Rich, source: &str) -> Rich {
        let color = match self {
            Self::Plain => return rich.text(source),
            Self::Keyword | Self::Control => SKILL,
            Self::Type => ColorToken::Info,
            Self::Function => ColorToken::Accent,
            Self::Name => ColorToken::Text,
            Self::String | Self::Added => DIFF_ADDED,
            Self::Number => ColorToken::Warning,
            Self::Operator => ColorToken::TextSubtle,
            Self::Removed => DIFF_REMOVED,
            Self::Comment => ColorToken::TextMuted,
        };
        rich.span(
            source,
            Span {
                color: Some(color.into()),
                ..Span::default()
            },
        )
    }
}

pub(super) fn can_highlight(source: &str, language: Language) -> bool {
    language != Language::Plain && source.len() <= HIGHLIGHT_BYTE_LIMIT
}

pub(super) fn highlight(source: &str, language: Language) -> Rich {
    if !can_highlight(source, language) {
        return Rich::from(source);
    }
    Lexer::new(source, language).fold(rich(), |out, (part, kind)| kind.paint(out, part))
}

/// Retains lexical context across lines while projecting the same line contents as `str::lines`.
pub(super) fn highlight_lines(source: &str, language: Language) -> Vec<Rich> {
    if !can_highlight(source, language) {
        return source.lines().map(Rich::from).collect();
    }
    paint_lines(source, language, |line| {
        line.lines().next().unwrap_or_default()
    })
}

pub(super) struct OctoiiCodeHighlighter;

impl CodeHighlighter for OctoiiCodeHighlighter {
    fn highlight(&self, language: &str, code: &str) -> Option<Vec<Rich>> {
        let language = Language::from_fence(language);
        if !can_highlight(code, language) {
            // Returning None would select Octara's built-in highlighter.
            return Some(code.split('\n').map(Rich::from).collect());
        }
        let mut lines = paint_lines(code, language, |line| {
            line.strip_suffix('\n').unwrap_or(line)
        });
        // Octara validates against split('\n'), including CR and the trailing empty line.
        if code.is_empty() || code.ends_with('\n') {
            lines.push(Rich::from(""));
        }
        Some(lines)
    }
}

fn paint_lines(source: &str, language: Language, visible_line: impl Fn(&str) -> &str) -> Vec<Rich> {
    let mut tokens = Lexer::new(source, language).peekable();
    let mut consumed = 0;
    source
        .split_inclusive('\n')
        .map(|raw_line| {
            let line = visible_line(raw_line);
            let mut out = rich();
            let mut start = 0;
            while start < raw_line.len() {
                let (part, kind) = *tokens.peek().expect("lexer covers the whole source");
                let size = (part.len() - consumed).min(raw_line.len() - start);
                let visible = size.min(line.len().saturating_sub(start));
                if visible != 0 {
                    out = kind.paint(out, &part[consumed..consumed + visible]);
                }
                start += size;
                consumed += size;
                if consumed == part.len() {
                    tokens.next();
                    consumed = 0;
                }
            }
            out
        })
        .collect()
}

struct Lexer<'a> {
    rest: &'a str,
    language: Language,
    previous: Option<char>,
}

impl<'a> Lexer<'a> {
    fn new(source: &'a str, language: Language) -> Self {
        Self {
            rest: source,
            language,
            previous: None,
        }
    }

    fn token(&self, first: char) -> (usize, Kind) {
        use Language::*;
        let source = self.rest;
        let language = self.language;
        if language == Plain {
            return (source.len(), Kind::Plain);
        }
        if language == Diff {
            return (
                source.find('\n').map_or(source.len(), |end| end + 1),
                diff_kind(source),
            );
        }
        if first.is_whitespace() {
            return (prefix_len(source, char::is_whitespace), Kind::Plain);
        }
        if matches!(language, Rust | TypeScript | JavaScript) {
            if source.starts_with("//") {
                return (line_len(source), Kind::Comment);
            }
            if source.starts_with("/*") {
                return (block_comment_len(source, language), Kind::Comment);
            }
        }
        if first == '#'
            && (matches!(language, Python | Toml)
                || language == Shell && self.previous.is_none_or(shell_word_boundary))
        {
            return (line_len(source), Kind::Comment);
        }
        if let Some(size) = string_len(source, language) {
            let kind = if language == Json && source[size..].trim_start().starts_with(':') {
                Kind::Name
            } else {
                Kind::String
            };
            return (size, kind);
        }
        if language == Rust && first == '\'' {
            let size = prefix_len(&source[1..], identifier_continue);
            return (1 + size, Kind::Type);
        }
        if language == Shell && first == '$' {
            return (shell_variable_len(source), Kind::Name);
        }
        if first.is_ascii_digit() {
            return (number_len(source), Kind::Number);
        }
        if identifier_start(first) {
            let size = if language == Toml {
                prefix_len(source, |c| identifier_continue(c) || c == '-')
            } else {
                prefix_len(source, identifier_continue)
            };
            return (size, word_kind(&source[..size], &source[size..], language));
        }
        let kind = if "=<>!+-*/%&|^~?".contains(first) {
            Kind::Operator
        } else {
            Kind::Plain
        };
        (first.len_utf8(), kind)
    }
}

impl<'a> Iterator for Lexer<'a> {
    type Item = (&'a str, Kind);

    fn next(&mut self) -> Option<Self::Item> {
        let first = self.rest.chars().next()?;
        let (size, kind) = self.token(first);
        let (part, rest) = self.rest.split_at(size);
        self.rest = rest;
        self.previous = part.chars().next_back();
        Some((part, kind))
    }
}

fn diff_kind(source: &str) -> Kind {
    if ["@@", "diff ", "index ", "--- ", "+++ ", "\\ "]
        .iter()
        .any(|head| source.starts_with(head))
    {
        Kind::Comment
    } else if source.starts_with('+') {
        Kind::Added
    } else if source.starts_with('-') {
        Kind::Removed
    } else {
        Kind::Plain
    }
}

fn line_len(source: &str) -> usize {
    source.find('\n').unwrap_or(source.len())
}

fn prefix_len(source: &str, predicate: impl Fn(char) -> bool) -> usize {
    source.find(|c| !predicate(c)).unwrap_or(source.len())
}

fn block_comment_len(source: &str, language: Language) -> usize {
    let mut depth = 1;
    let mut index = 2;
    while let Some(pair) = source.as_bytes().get(index..index + 2) {
        match pair {
            b"*/" => {
                depth -= 1;
                if depth == 0 {
                    return index + 2;
                }
                index += 2;
            }
            b"/*" if language == Language::Rust => {
                depth += 1;
                index += 2;
            }
            _ => index += 1,
        }
    }
    source.len()
}

#[derive(Clone, Copy)]
enum Escapes {
    Backslash,
    Literal,
}

fn quoted_len(source: &str, delimiter: &str, escapes: Escapes) -> usize {
    let mut chars = source[delimiter.len()..].char_indices();
    while let Some((index, ch)) = chars.next() {
        let index = index + delimiter.len();
        if source[index..].starts_with(delimiter) {
            return index + delimiter.len();
        }
        if ch == '\\' && matches!(escapes, Escapes::Backslash) {
            chars.next();
        }
    }
    source.len()
}

fn string_len(source: &str, language: Language) -> Option<usize> {
    use Language::*;
    let (prefix, quoted) = match language {
        Rust => {
            if let Some(size) = rust_raw_len(source) {
                return Some(size);
            }
            let prefix = usize::from(
                ["b\"", "c\"", "b'"]
                    .iter()
                    .any(|part| source.starts_with(part)),
            );
            let quoted = &source[prefix..];
            if quoted.starts_with('\'') {
                return rust_char_len(quoted).map(|size| prefix + size);
            }
            (prefix, quoted)
        }
        Python => {
            let prefix = prefix_len(source, |c| "rRbBuUfF".contains(c));
            let prefix = if prefix <= 2 { prefix } else { 0 };
            (prefix, &source[prefix..])
        }
        _ => (0, source),
    };
    let first = quoted.chars().next()?;
    let delimiter = match first {
        '"' if matches!(language, Python | Toml) && quoted.starts_with("\"\"\"") => "\"\"\"",
        '\'' if matches!(language, Python | Toml) && quoted.starts_with("'''") => "'''",
        '"' => "\"",
        '\'' if language != Json => "'",
        '`' if matches!(language, TypeScript | JavaScript | Shell) => "`",
        _ => return None,
    };
    let escapes = match (language, first) {
        (Shell | Toml, '\'') => Escapes::Literal,
        _ => Escapes::Backslash,
    };
    Some(prefix + quoted_len(quoted, delimiter, escapes))
}

fn rust_raw_len(source: &str) -> Option<usize> {
    let marker = source
        .strip_prefix(['b', 'c'])
        .unwrap_or(source)
        .strip_prefix('r')?;
    let hashes = prefix_len(marker, |c| c == '#');
    let content = marker[hashes..].strip_prefix('"')?;
    let suffix = &marker[..hashes];
    Some(
        content
            .match_indices('"')
            .find_map(|(index, _)| {
                content[index + 1..]
                    .starts_with(suffix)
                    .then_some(source.len() - content.len() + index + 1 + hashes)
            })
            .unwrap_or(source.len()),
    )
}

fn rust_char_len(source: &str) -> Option<usize> {
    let content = &source[1..];
    let first = content.chars().next()?;
    let size = if first == '\\' {
        match content.as_bytes().get(1)? {
            b'u' if content.starts_with("\\u{") => content.find('}')? + 1,
            b'x' => 4,
            _ => 1 + content[1..].chars().next()?.len_utf8(),
        }
    } else if first == '\'' || first.is_control() {
        return None;
    } else {
        first.len_utf8()
    };
    (content.as_bytes().get(size) == Some(&b'\'')).then_some(size + 2)
}

fn shell_word_boundary(c: char) -> bool {
    c.is_whitespace() || ";&|()<>".contains(c)
}

fn shell_variable_len(source: &str) -> usize {
    let rest = &source[1..];
    if let Some(end) = rest.strip_prefix('{').and_then(|value| value.find('}')) {
        3 + end
    } else if rest.starts_with(['$', '?', '#', '!', '@', '*', '-']) {
        2
    } else {
        1 + prefix_len(rest, identifier_continue)
    }
}

fn number_len(source: &str) -> usize {
    let mut bytes = source.bytes().peekable();
    let mut end = 0;
    let mut previous = None;
    while let Some(byte) = bytes.next() {
        let numeric = match byte {
            b'.' => bytes.peek().is_some_and(u8::is_ascii_digit),
            b'+' | b'-' => {
                matches!(previous, Some(b'e' | b'E'))
                    && bytes.peek().is_some_and(u8::is_ascii_digit)
            }
            _ => byte.is_ascii_alphanumeric() || byte == b'_',
        };
        if !numeric {
            break;
        }
        end += 1;
        previous = Some(byte);
    }
    end
}

fn identifier_start(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

fn identifier_continue(c: char) -> bool {
    identifier_start(c)
        || c.is_numeric()
        // Keep standalone combining diacritics with the identifier they modify.
        || matches!(c, '\u{0300}'..='\u{036f}' | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}' | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}')
}

fn word_kind(word: &str, tail: &str, language: Language) -> Kind {
    use Language::*;
    let keywords = match language {
        Rust => {
            "as async const crate dyn enum extern fn impl let mod move mut pub ref self Self static struct super trait type unsafe use where"
        }
        TypeScript | JavaScript => {
            "as async class const constructor declare delete export extends from function get global implements import in instanceof interface keyof let namespace new of override private protected public readonly satisfies set static super this type typeof var void with yield"
        }
        Python => {
            "and as assert async class def del from global import in is lambda nonlocal not or pass with"
        }
        Shell => {
            "case do done elif else esac export fi for function in local readonly select set then time trap until while unset"
        }
        _ => "",
    };
    let control = match language {
        Rust => "await break continue else for if in loop match return while yield",
        TypeScript | JavaScript => {
            "await break case catch continue default do else finally for if return switch throw try while"
        }
        Python => {
            "await break continue elif else except finally for if match case raise return try while yield"
        }
        _ => "",
    };
    match word {
        "true" | "false" | "null" | "undefined" | "None" | "True" | "False" | "inf" | "nan"
            if !matches!(language, Shell) =>
        {
            Kind::Number
        }
        _ if keywords
            .split_ascii_whitespace()
            .any(|keyword| keyword == word) =>
        {
            Kind::Keyword
        }
        _ if control
            .split_ascii_whitespace()
            .any(|keyword| keyword == word) =>
        {
            Kind::Control
        }
        _ if matches!(language, Rust | TypeScript | JavaScript | Python) => {
            let tail = tail.trim_start();
            if tail.starts_with('(')
                || language == Rust && tail.starts_with('!') && !tail.starts_with("!=")
            {
                Kind::Function
            } else if word.starts_with(char::is_uppercase)
                || matches!(
                    word,
                    "bool"
                        | "str"
                        | "char"
                        | "usize"
                        | "isize"
                        | "i8"
                        | "i16"
                        | "i32"
                        | "i64"
                        | "i128"
                        | "u8"
                        | "u16"
                        | "u32"
                        | "u64"
                        | "u128"
                        | "f32"
                        | "f64"
                        | "string"
                        | "number"
                        | "boolean"
                        | "unknown"
                        | "never"
                        | "any"
                )
            {
                Kind::Type
            } else {
                Kind::Name
            }
        }
        _ if language == Toml => Kind::Name,
        _ => Kind::Plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_rich_text_preserve_unicode_source_and_line_endings() {
        let source = "\r\n\tlet é = \"你好 🌙\";\n/* α\nbeta */\r\n\nlast\r";
        assert!(Lexer::new(source, Language::Rust).any(|part| part == ("é", Kind::Name)));
        for language in [
            Language::Plain,
            Language::Rust,
            Language::TypeScript,
            Language::JavaScript,
            Language::Json,
            Language::Shell,
            Language::Toml,
            Language::Python,
            Language::Diff,
        ] {
            let parts = Lexer::new(source, language)
                .map(|(text, _)| text)
                .collect::<String>();
            assert_eq!(parts, source);
            assert_eq!(highlight(source, language).as_str(), source);
            let lines = highlight_lines(source, language);
            assert!(lines.iter().map(Rich::as_str).eq(source.lines()));
        }
        assert!(highlight_lines("", Language::Rust).is_empty());
    }

    #[test]
    fn recognizes_common_language_tokens() {
        let cases = [
            (
                "rust",
                "let s = r##\"東京\"#\"##; /* outer /* 漢 */ still */ 'λ' 'a",
                "r##\"東京\"#\"##",
                Kind::String,
            ),
            (
                "rs",
                "/* outer /* 漢 */ still */",
                "/* outer /* 漢 */ still */",
                Kind::Comment,
            ),
            ("rs", "'静' 'lifetime", "'lifetime", Kind::Type),
            (
                "tsx example.tsx",
                "const item: Widget = build(`你好`);",
                "Widget",
                Kind::Type,
            ),
            ("js", "await fetch(url);", "fetch", Kind::Function),
            ("json", "{\"項目\": 3.2e-3}", "\"項目\"", Kind::Name),
            ("bash", "echo ${USER} $# # 日本語", "${USER}", Kind::Name),
            (
                "toml",
                "feature-name = '''多\n行'''",
                "'''多\n行'''",
                Kind::String,
            ),
            (
                "python",
                "def f():\n    return f\"{文字}\"",
                "f\"{文字}\"",
                Kind::String,
            ),
            (
                "diff",
                "--- a/文字\n+++ b/文字\n+ added\n- removed",
                "+ added\n",
                Kind::Added,
            ),
        ];
        for (language, source, token, kind) in cases {
            assert!(
                Lexer::new(source, Language::from_fence(language))
                    .any(|part| part == (token, kind)),
                "{language}: {token}"
            );
        }
        assert_eq!(Language::from_path("workspace/Cargo.toml"), Language::Toml);
        assert_eq!(Language::from_path("src/App.TSX"), Language::TypeScript);
        assert_eq!(Language::from_path("workspace/README.md"), Language::Plain);
    }

    #[test]
    fn highlights_multiline_tokens() {
        let source = "let α = 1;\n/* one\n二 */";
        let lines = highlight_lines(source, Language::Rust);
        assert_ne!(lines[0], Rich::from("let α = 1;"));
        assert_ne!(lines[2], Rich::from("二 */"));
    }

    #[test]
    fn scoped_highlighter_preserves_exact_lines_and_limits_lexing() {
        let source = "/* one\r\n二 */\n";
        let lines = OctoiiCodeHighlighter.highlight("rust", source).unwrap();
        assert!(lines.iter().map(Rich::as_str).eq(source.split('\n')));
        assert_ne!(lines[1], Rich::from("二 */"));

        let oversized = format!("let α = 1;\n{}", "x".repeat(HIGHLIGHT_BYTE_LIMIT));
        let lines = OctoiiCodeHighlighter.highlight("rust", &oversized).unwrap();
        assert!(lines.into_iter().eq(oversized.split('\n').map(Rich::from)));
    }
}
