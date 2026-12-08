use std::{collections::BTreeSet, ops::Range};

use pulldown_cmark::{Event, Parser, Tag};

use super::{
    Choice, Directive, DirectiveAttrs, MAX_BYTES, MAX_DIRECTIVES, Reference, choice_id, parse,
};

#[derive(Debug, PartialEq)]
pub enum Part<'a> {
    Markdown(&'a str),
    Directive(Directive),
}

struct Frame<'a> {
    source: Range<usize>,
    name: &'a str,
    attrs: DirectiveAttrs,
    body: String,
    complete: bool,
    oversized: bool,
}

/// Split a message into ordinary Markdown and validated directive blocks.
/// Code fences never activate directives. Choice IDs are unique over the
/// whole document, including directives beyond the display budget.
pub fn parse_document(markdown: &str) -> Vec<Part<'_>> {
    let mut frames = Vec::new();
    let mut active: Option<(Frame<'_>, usize)> = None;
    let mut offset = 0;
    let mut opaque = Parser::new(markdown)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => Some(range),
            _ => None,
        })
        .peekable();

    for line in markdown.split_inclusive('\n') {
        let (quote, text) = quotation(line);
        let start = offset;
        offset += line.len();

        if let Some((frame, depth)) = active.as_mut() {
            if quote < *depth {
                frames.push(active.take().expect("open frame").0);
            } else {
                frame.source.end = offset;
                let body = strip_quote(line, *depth);
                if quote == *depth && text.trim() == ":::" {
                    frame.complete = true;
                    frames.push(active.take().expect("open frame").0);
                } else {
                    let remaining = MAX_BYTES.saturating_sub(frame.body.len());
                    frame.oversized |= body.len() > remaining;
                    frame
                        .body
                        .push_str(&body[..body.floor_char_boundary(remaining)]);
                }
                continue;
            }
        }

        while opaque.peek().is_some_and(|range| range.end <= start) {
            opaque.next();
        }
        if opaque.peek().is_some_and(|range| range.start < offset) {
            continue;
        }
        let Some(text) = markdown_indent(text) else {
            continue;
        };
        if let Some((name, attrs)) = header(text) {
            active = Some((
                Frame {
                    source: start..offset,
                    name,
                    attrs,
                    body: String::new(),
                    complete: false,
                    oversized: false,
                },
                quote,
            ));
        }
    }
    if let Some((frame, _)) = active {
        frames.push(frame);
    }

    let mut seen = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for frame in &frames {
        if let Some(id) = choice_id(frame.name, &frame.attrs)
            && !seen.insert(id.to_owned())
        {
            repeated.insert(id.to_owned());
        }
    }

    let mut parts = Vec::new();
    let mut position = 0;
    for (index, frame) in frames.into_iter().enumerate() {
        if let Some(text) = markdown
            .get(position..frame.source.start)
            .filter(|s| !s.is_empty())
        {
            parts.push(Part::Markdown(text));
        }
        position = frame.source.end;
        let allowed = index < MAX_DIRECTIVES
            && !frame.oversized
            && choice_id(frame.name, &frame.attrs).is_none_or(|id| !repeated.contains(id));
        parts.push(Part::Directive(parse(
            frame.name,
            &frame.attrs,
            &frame.body,
            frame.complete,
            allowed,
        )));
    }
    if let Some(text) = markdown.get(position..).filter(|s| !s.is_empty()) {
        parts.push(Part::Markdown(text));
    }
    parts
}

pub fn committed_choices(markdown: &str) -> Vec<Choice> {
    parse_document(markdown)
        .into_iter()
        .filter_map(|part| match part {
            Part::Directive(Directive::Choice(choice)) if choice.complete => Some(choice),
            _ => None,
        })
        .collect()
}

pub fn committed_references(markdown: &str) -> Vec<Reference> {
    parse_document(markdown)
        .into_iter()
        .filter_map(|part| match part {
            Part::Directive(Directive::Ref(reference)) => Some(reference),
            _ => None,
        })
        .collect()
}

fn markdown_indent(text: &str) -> Option<&str> {
    let trimmed = text.trim_start_matches(' ');
    (text.len() - trimmed.len() <= 3 && !trimmed.starts_with('\t')).then_some(trimmed)
}

fn quote_prefix(line: &str) -> Option<&str> {
    let remainder = markdown_indent(line)?.strip_prefix('>')?;
    Some(remainder.strip_prefix(' ').unwrap_or(remainder))
}

fn quotation(mut line: &str) -> (usize, &str) {
    let mut depth = 0;
    while let Some(body) = quote_prefix(line) {
        line = body;
        depth += 1;
    }
    (depth, line)
}

fn strip_quote(mut line: &str, depth: usize) -> &str {
    for _ in 0..depth {
        line = quote_prefix(line).expect("quote depth verified");
    }
    line
}

fn header(line: &str) -> Option<(&str, DirectiveAttrs)> {
    let line = line.trim_end().strip_prefix(":::")?;
    let end = line.find(char::is_whitespace).unwrap_or(line.len());
    let (name, mut input) = line.split_at(end);
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let mut attrs = Vec::new();
    while !input.trim_start().is_empty() {
        input = input.trim_start();
        let delimiter = input.find('=')?;
        let (key, value) = input.split_at(delimiter);
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let value = &value[1..];
        let (value, remainder) = if let Some((quote, rest)) = value
            .strip_prefix('"')
            .map(|rest| ('"', rest))
            .or_else(|| value.strip_prefix('\'').map(|rest| ('\'', rest)))
        {
            rest.split_once(quote)?
        } else {
            value.split_at(value.find(char::is_whitespace).unwrap_or(value.len()))
        };
        if value.is_empty() || remainder.starts_with(|c: char| !c.is_whitespace()) {
            return None;
        }
        attrs.push((key.to_owned(), value.to_owned()));
        input = remainder;
    }
    Some((name, attrs))
}
