//! Conservative, pure Rust shell syntax for permission decisions.
//!
//! A successful parse contains every statically named command. Dynamic programs,
//! substitutions, functions and unsupported grammar return an error, never a grant.

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedLine {
    pub commands: Vec<String>,
    pub patterns: Vec<String>,
    pub is_read_only: bool,
    pub ast: Vec<Command>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    pub words: Vec<String>,
    pub redirects: Vec<Redirect>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Redirect {
    Input(String),
    Output(String),
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ParseError {
    #[error("unsupported or dynamic shell syntax")]
    Dynamic,
    #[error("unbalanced or incomplete shell syntax")]
    Syntax,
}

pub struct Line;

impl Line {
    pub fn read(source: &str) -> Result<ParsedLine, ParseError> {
        let tokens = lex(source)?;
        let mut ast = Vec::new();
        let mut command = Command {
            words: Vec::new(),
            redirects: Vec::new(),
        };
        let mut depth = 0usize;
        let mut tokens = tokens.into_iter().peekable();
        while let Some(token) = tokens.next() {
            match token {
                Token::Word(word) => command.words.push(word),
                Token::Redirect(operator) => {
                    // A numeric word immediately preceding the operator is an fd.
                    if command
                        .words
                        .last()
                        .is_some_and(|word| word.bytes().all(|b| b.is_ascii_digit()))
                    {
                        command.words.pop();
                    }
                    let Some(Token::Word(target)) = tokens.next() else {
                        return Err(ParseError::Syntax);
                    };
                    command.redirects.push(if operator.contains('>') {
                        Redirect::Output(target)
                    } else {
                        Redirect::Input(target)
                    });
                }
                Token::Open => {
                    if !command.words.is_empty() {
                        return Err(ParseError::Dynamic);
                    }
                    depth += 1;
                }
                Token::Close => {
                    if depth == 0 {
                        return Err(ParseError::Syntax);
                    }
                    depth -= 1;
                    finish(&mut command, &mut ast)?;
                }
                Token::Separator => finish(&mut command, &mut ast)?,
            }
        }
        if depth != 0 {
            return Err(ParseError::Syntax);
        }
        finish(&mut command, &mut ast)?;
        let commands = ast.iter().map(|c| c.words.join(" ")).collect();
        let patterns = ast.iter().map(pattern).collect();
        let is_read_only = !ast.is_empty() && ast.iter().all(read_only);
        Ok(ParsedLine {
            commands,
            patterns,
            is_read_only,
            ast,
        })
    }
}

fn finish(command: &mut Command, ast: &mut Vec<Command>) -> Result<(), ParseError> {
    while command.words.first().is_some_and(|word| assignment(word)) {
        command.words.remove(0);
    }
    if command.words.is_empty() {
        if !command.redirects.is_empty() {
            return Err(ParseError::Dynamic);
        }
        return Ok(());
    }
    if command.words[0].contains(['$', '*', '?', '[', '=']) {
        return Err(ParseError::Dynamic);
    }
    ast.push(std::mem::replace(
        command,
        Command {
            words: Vec::new(),
            redirects: Vec::new(),
        },
    ));
    Ok(())
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
    })
}

fn pattern(command: &Command) -> String {
    let words = &command.words;
    let prefix = if matches!(
        words[0].as_str(),
        "git" | "cargo" | "npm" | "pnpm" | "rustup"
    ) {
        words.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    } else {
        words[0].clone()
    };
    format!("{prefix} *")
}

fn read_only(command: &Command) -> bool {
    if command
        .redirects
        .iter()
        .any(|r| matches!(r, Redirect::Output(_)))
        || command.words.iter().any(|w| w.contains('$'))
    {
        return false;
    }
    let args = &command.words[1..];
    match command.words[0].as_str() {
        "pwd" | "ls" | "cat" | "head" | "tail" | "wc" | "true" | "false" | "echo" | "printf"
        | "which" | "whoami" | "uname" => true,
        "rg" | "grep" => !args.iter().any(|a| a == "--pre" || a.starts_with("--pre=")),
        "find" => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-delete"
                    | "-fprint"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "git" => {
            args.first().is_some_and(|a| {
                matches!(
                    a.as_str(),
                    "status" | "log" | "show" | "diff" | "ls-files" | "rev-parse"
                )
            }) && !args.iter().any(|a| {
                a == "--output"
                    || a.starts_with("--output=")
                    || a == "--ext-diff"
                    || a == "--textconv"
            })
        }
        _ => false,
    }
}

enum Token {
    Word(String),
    Redirect(String),
    Separator,
    Open,
    Close,
}

fn lex(source: &str) -> Result<Vec<Token>, ParseError> {
    let mut chars = source.chars().peekable();
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    while let Some(ch) = chars.next() {
        if ch == '`' || ch == '$' && matches!(chars.peek(), Some('(' | '{')) {
            return Err(ParseError::Dynamic);
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                word.push(chars.next().ok_or(ParseError::Syntax)?);
            } else {
                word.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                word.push(chars.next().ok_or(ParseError::Syntax)?);
                started = true;
            }
            ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '(' | ')' | '<' | '>' => {
                if started {
                    tokens.push(Token::Word(std::mem::take(&mut word)));
                    started = false;
                }
                match ch {
                    '(' => tokens.push(Token::Open),
                    ')' => tokens.push(Token::Close),
                    '|' | '&' | ';' | '\n' => {
                        if matches!(ch, '|' | '&') && chars.peek() == Some(&ch) {
                            chars.next();
                        }
                        tokens.push(Token::Separator);
                    }
                    '<' | '>' => {
                        let mut operator = ch.to_string();
                        if chars.peek() == Some(&ch) {
                            operator.push(chars.next().unwrap());
                        }
                        if ch == '<' && operator.len() > 1 {
                            return Err(ParseError::Dynamic);
                        }
                        tokens.push(Token::Redirect(operator));
                    }
                    _ => {}
                }
            }
            '#' if !started => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                tokens.push(Token::Separator);
            }
            '{' | '}' => return Err(ParseError::Dynamic),
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(ParseError::Syntax);
    }
    if started {
        tokens.push(Token::Word(word));
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_pipelines_quotes_and_environment() {
        let line =
            Line::read("LANG=C git status && (cat 'a b' | head -n 2); cargo test --lib").unwrap();
        assert_eq!(
            line.commands,
            ["git status", "cat a b", "head -n 2", "cargo test --lib"]
        );
        assert_eq!(
            line.patterns,
            ["git status *", "cat *", "head *", "cargo test *"]
        );
        assert!(!line.is_read_only);
        assert!(
            Line::read("cat 'a b' | head -n 2 || pwd")
                .unwrap()
                .is_read_only
        );
    }

    #[test]
    fn output_and_dynamic_syntax_cannot_claim_read_only() {
        for line in [
            "cat a > b",
            "echo x >> b",
            "git diff --output=x",
            "find . -delete",
            "rg --pre=evil x",
        ] {
            assert!(!Line::read(line).unwrap().is_read_only, "{line}");
        }
        for line in [
            "echo $(touch /tmp/x)",
            "echo `id`",
            "$PROGRAM x",
            "f() { cat a; }",
            "cat 'unterminated",
        ] {
            assert!(Line::read(line).is_err(), "{line}");
        }
        assert!(Line::read("cat < input").unwrap().is_read_only);
    }
}
