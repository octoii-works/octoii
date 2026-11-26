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

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Command {
    pub words: Vec<String>,
    pub environment: Vec<(String, String)>,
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
        let mut parser = Parser {
            tokens: tokens.into_iter().peekable(),
        };
        let ast = parser.list(End::Top)?;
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

enum End {
    Top,
    Group,
}
struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
}
impl Parser {
    fn list(&mut self, end: End) -> Result<Vec<Command>, ParseError> {
        let mut commands = Vec::new();
        while matches!(self.tokens.peek(), Some(Token::Newline)) {
            self.tokens.next();
        }
        loop {
            let Some(token) = self.tokens.peek() else {
                return match end {
                    End::Top => Ok(commands),
                    End::Group => Err(ParseError::Syntax),
                };
            };
            if matches!(token, Token::Close) {
                return match end {
                    End::Top => Err(ParseError::Syntax),
                    End::Group if commands.is_empty() => Err(ParseError::Syntax),
                    End::Group => {
                        self.tokens.next();
                        Ok(commands)
                    }
                };
            }
            let mut term = if matches!(token, Token::Open) {
                self.tokens.next();
                let mut grouped = self.list(End::Group)?;
                let redirects = self.redirects()?;
                for command in &mut grouped {
                    command.redirects.extend(redirects.clone());
                }
                grouped
            } else {
                vec![self.command()?]
            };
            commands.append(&mut term);
            match self.tokens.peek() {
                None => {
                    return match end {
                        End::Top => Ok(commands),
                        End::Group => Err(ParseError::Syntax),
                    };
                }
                Some(Token::Close) => continue,
                Some(Token::Binary) => {
                    self.tokens.next();
                    while matches!(self.tokens.peek(), Some(Token::Newline)) {
                        self.tokens.next();
                    }
                    if matches!(
                        self.tokens.peek(),
                        None | Some(Token::Close | Token::Sequence | Token::Binary)
                    ) {
                        return Err(ParseError::Syntax);
                    }
                }
                Some(Token::Sequence | Token::Newline) => {
                    self.tokens.next();
                    while matches!(self.tokens.peek(), Some(Token::Newline)) {
                        self.tokens.next();
                    }
                    if matches!(self.tokens.peek(), Some(Token::Sequence | Token::Binary)) {
                        return Err(ParseError::Syntax);
                    }
                }
                _ => return Err(ParseError::Syntax),
            }
        }
    }
    fn redirects(&mut self) -> Result<Vec<Redirect>, ParseError> {
        let mut redirects = Vec::new();
        while let Some(Token::Redirect(_)) = self.tokens.peek() {
            let Some(Token::Redirect(operator)) = self.tokens.next() else {
                unreachable!()
            };
            let Some(Token::Word(target)) = self.tokens.next() else {
                return Err(ParseError::Syntax);
            };
            redirects.push(if operator.contains('>') {
                Redirect::Output(target)
            } else {
                Redirect::Input(target)
            });
        }
        Ok(redirects)
    }
    fn command(&mut self) -> Result<Command, ParseError> {
        let mut command = Command::default();
        while matches!(
            self.tokens.peek(),
            Some(Token::Word(_) | Token::Redirect(_))
        ) {
            if matches!(self.tokens.peek(), Some(Token::Redirect(_))) {
                command.redirects.extend(self.redirects()?);
            } else if let Some(Token::Word(word)) = self.tokens.next() {
                if command.words.is_empty() && assignment(&word) {
                    let (name, value) = word.split_once('=').unwrap();
                    command.environment.push((name.into(), value.into()));
                } else {
                    command.words.push(word);
                }
            }
        }
        let Some(program) = command.words.first() else {
            return Err(ParseError::Dynamic);
        };
        if program.contains(['$', '*', '?', '[', '='])
            || program.chars().any(char::is_whitespace)
            || matches!(
                program.as_str(),
                "if" | "then"
                    | "elif"
                    | "else"
                    | "fi"
                    | "for"
                    | "do"
                    | "done"
                    | "case"
                    | "esac"
                    | "while"
                    | "until"
                    | "function"
                    | "select"
                    | "time"
                    | "coproc"
                    | "!"
                    | "[["
                    | "]]"
            )
        {
            return Err(ParseError::Dynamic);
        }
        Ok(command)
    }
}

impl Command {
    pub fn has_safe_environment(&self) -> bool {
        self.environment.iter().all(|(name, value)| {
            matches!(
                name.as_str(),
                "LANG" | "LC_ALL" | "LC_CTYPE" | "LC_MESSAGES" | "TZ"
            ) && !value.contains('$')
        })
    }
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
    if words.get(1).is_some_and(|word| word.starts_with('-'))
        && matches!(
            words[0].as_str(),
            "git" | "cargo" | "npm" | "pnpm" | "rustup"
        )
    {
        return words.join(" ");
    }
    format!("{prefix} *")
}

fn read_only(command: &Command) -> bool {
    if !command.has_safe_environment()
        || command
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
        "rg" | "grep" => !args.iter().any(|a| {
            a == "--pre"
                || a.starts_with("--pre=")
                || a == "--hostname-bin"
                || a.starts_with("--hostname-bin=")
        }),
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
    Sequence,
    Binary,
    Newline,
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
        if quote != Some('\'')
            && (ch == '`' || ch == '$' && matches!(chars.peek(), Some('(' | '{')))
        {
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
                    if !matches!(ch, '<' | '>') || !word.bytes().all(|b| b.is_ascii_digit()) {
                        tokens.push(Token::Word(std::mem::take(&mut word)));
                    } else {
                        word.clear();
                    }
                    started = false;
                }
                match ch {
                    '(' => tokens.push(Token::Open),
                    ')' => tokens.push(Token::Close),
                    '\n' => tokens.push(Token::Newline),
                    ';' => tokens.push(Token::Sequence),
                    '|' => {
                        if chars.peek() == Some(&'|') {
                            chars.next();
                        }
                        tokens.push(Token::Binary);
                    }
                    '&' => {
                        if chars.peek() == Some(&'&') {
                            chars.next();
                            tokens.push(Token::Binary);
                        } else {
                            tokens.push(Token::Sequence);
                        }
                    }
                    '<' | '>' => {
                        let mut operator = ch.to_string();
                        if chars.peek() == Some(&'(') {
                            return Err(ParseError::Dynamic);
                        }
                        if chars.peek() == Some(&ch) {
                            operator.push(chars.next().unwrap());
                        }
                        if chars.peek() == Some(&'&') {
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
                tokens.push(Token::Newline);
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

    #[test]
    fn group_redirects_incomplete_operators_and_environment_are_conservative() {
        for source in [
            "git status &&",
            "cat | | head",
            "(cat) echo hi",
            "()",
            "cat;;ls",
            "cat <(touch file)",
            "X=rm",
        ] {
            assert!(Line::read(source).is_err(), "{source}");
        }
        assert!(!Line::read("(cat a | head) > output").unwrap().is_read_only);
        assert!(!Line::read("PATH=/tmp git status").unwrap().is_read_only);
        assert!(!Line::read("BASH_ENV=evil cat a").unwrap().is_read_only);
        assert!(!Line::read("rg --hostname-bin=evil a").unwrap().is_read_only);
        assert!(
            Line::read("LANG=C git status &&\n cat < input")
                .unwrap()
                .is_read_only
        );
        assert_eq!(
            Line::read("echo '$(literal)' # $(ignored)")
                .unwrap()
                .commands,
            ["echo $(literal)"]
        );
    }
}
