//! ReDoS-safe linear-time server-side grep engine (`regex 1.13`) supporting literal/regex,
//! smart-case, whole-word, invert-match (`-v`), surrounding context (`-B`/`-A`), and exact match spans.

use octoii_core::{GrepMatch, GrepQuery, GrepSpan, KernelError};
use regex::{Regex, RegexBuilder};

pub const MAX_GREP_PATTERN_BYTES: usize = 256;
pub const MAX_GREP_MATCHES: u16 = 500;
pub const MAX_GREP_CONTEXT_LINES: u8 = 10;
const MAX_REGEX_SIZE_BYTES: usize = 1024 * 1024;

/// Compiles `query` into a bounded O(n) linear-time [`Regex`], rejecting invalid or oversized patterns.
pub fn compile_grep_regex(query: &GrepQuery) -> Result<Regex, KernelError> {
    if query.pattern.is_empty() || query.pattern.len() > MAX_GREP_PATTERN_BYTES {
        return Err(KernelError::eperm(
            "proc.grep pattern must be between 1 and 256 bytes",
        ));
    }

    let case_insensitive = query.case_insensitive
        || (query.smart_case && !query.pattern.chars().any(char::is_uppercase));

    let body = if query.regex {
        query.pattern.clone()
    } else {
        regex::escape(&query.pattern)
    };
    let expr = if query.word {
        format!(r"\b(?:{body})\b")
    } else {
        body
    };

    RegexBuilder::new(&expr)
        .case_insensitive(case_insensitive)
        .size_limit(MAX_REGEX_SIZE_BYTES)
        .dfa_size_limit(MAX_REGEX_SIZE_BYTES)
        .build()
        .map_err(|err| KernelError::eperm(format!("invalid proc.grep pattern: {err}")))
}

/// Runs `query` over ascending `(line_number, text)` entries, expanding deduplicated context lines
/// and recording exact UTF-8 byte spans for every match.
pub fn grep_lines(lines: &[(u64, String)], query: &GrepQuery) -> Result<Vec<GrepMatch>, KernelError> {
    let re = compile_grep_regex(query)?;
    let max_matches = usize::from(query.max_matches.clamp(1, MAX_GREP_MATCHES));
    let before = usize::from(query.context_before.min(MAX_GREP_CONTEXT_LINES));
    let after = usize::from(query.context_after.min(MAX_GREP_CONTEXT_LINES));

    let mut matched_indices: Vec<(usize, Vec<GrepSpan>)> = Vec::new();
    for (idx, (_, text)) in lines.iter().enumerate() {
        if query.invert_match {
            if !re.is_match(text) {
                matched_indices.push((idx, Vec::new()));
                if matched_indices.len() >= max_matches {
                    break;
                }
            }
        } else {
            let spans: Vec<GrepSpan> = re
                .find_iter(text)
                .filter_map(|m| {
                    let start = u32::try_from(m.start()).ok()?;
                    let end = u32::try_from(m.end()).ok()?;
                    Some(GrepSpan { start, end })
                })
                .collect();
            if !spans.is_empty() {
                matched_indices.push((idx, spans));
                if matched_indices.len() >= max_matches {
                    break;
                }
            }
        }
    }

    if matched_indices.is_empty() {
        return Ok(Vec::new());
    }

    if before == 0 && after == 0 {
        return Ok(matched_indices
            .into_iter()
            .map(|(idx, spans)| {
                let (line, text) = &lines[idx];
                GrepMatch {
                    line: *line,
                    text: text.clone(),
                    is_match: true,
                    spans,
                }
            })
            .collect());
    }

    // Expand context ranges cleanly without duplicating overlapping lines.
    let mut include = vec![false; lines.len()];
    let mut spans_by_idx: Vec<Option<Vec<GrepSpan>>> = vec![None; lines.len()];
    for (idx, spans) in matched_indices {
        let start = idx.saturating_sub(before);
        let end = idx.saturating_add(after).min(lines.len().saturating_sub(1));
        for slot in &mut include[start..=end] {
            *slot = true;
        }
        spans_by_idx[idx] = Some(spans);
    }

    let mut out = Vec::new();
    for (idx, included) in include.into_iter().enumerate() {
        if !included {
            continue;
        }
        let (line, text) = &lines[idx];
        let (is_match, spans) = match spans_by_idx[idx].take() {
            Some(spans) => (true, spans),
            None => (false, Vec::new()),
        };
        out.push(GrepMatch {
            line: *line,
            text: text.clone(),
            is_match,
            spans,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::KernelErrorCode;

    fn sample_lines() -> Vec<(u64, String)> {
        vec![
            (1, "boot: starting daemon".into()),
            (2, "info: listening on 127.0.0.1:8080".into()),
            (3, "warn: retry status=503 for user err".into()),
            (4, "error: connection timeout after 5000ms".into()),
            (5, "FATAL: status=500 panic at main.rs:42".into()),
            (6, "info: shutting down [ok]".into()),
        ]
    }

    #[test]
    fn regex_search_returns_exact_spans_and_smart_case() {
        let lines = sample_lines();

        // Regex alternation + digits
        let mut q = GrepQuery::regex(r"status=[45]\d\d");
        let hits = grep_lines(&lines, &q).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].spans, vec![GrepSpan { start: 12, end: 22 }]);
        assert_eq!(
            &hits[0].text[hits[0].spans[0].start as usize..hits[0].spans[0].end as usize],
            "status=503"
        );
        assert_eq!(hits[1].line, 5);
        assert_eq!(
            &hits[1].text[hits[1].spans[0].start as usize..hits[1].spans[0].end as usize],
            "status=500"
        );

        // smart_case: all-lowercase matches FATAL case-insensitively
        q = GrepQuery::literal("fatal");
        q.smart_case = true;
        assert_eq!(grep_lines(&lines, &q).unwrap().len(), 1);

        // smart_case: uppercase letter forces case-sensitive
        q = GrepQuery::literal("Fatal");
        q.smart_case = true;
        assert!(grep_lines(&lines, &q).unwrap().is_empty());
    }

    #[test]
    fn literal_escaping_word_boundary_invert_and_context_dedup() {
        let lines = sample_lines();

        // Literal mode escapes regex metacharacters like `[ok]`
        let literal = GrepQuery::literal("[ok]");
        let hits = grep_lines(&lines, &literal).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 6);

        // Whole-word match: `err` matches line 3 (`user err`) but NOT line 4 (`error:`)
        let mut word_q = GrepQuery::literal("err");
        word_q.word = true;
        let word_hits = grep_lines(&lines, &word_q).unwrap();
        assert_eq!(word_hits.len(), 1);
        assert_eq!(word_hits[0].line, 3);

        // Invert match (`-v`)
        let mut inv = GrepQuery::literal("info:");
        inv.invert_match = true;
        let inv_hits = grep_lines(&lines, &inv).unwrap();
        assert_eq!(
            inv_hits.iter().map(|m| m.line).collect::<Vec<_>>(),
            vec![1, 3, 4, 5]
        );
        assert!(inv_hits.iter().all(|m| m.is_match && m.spans.is_empty()));

        // Context lines (`-B 1 -A 1`) around adjacent matches (lines 3 & 5) deduplicate line 4!
        let mut ctx = GrepQuery::regex(r"status=[45]\d\d");
        ctx.context_before = 1;
        ctx.context_after = 1;
        let ctx_hits = grep_lines(&lines, &ctx).unwrap();
        assert_eq!(
            ctx_hits
                .iter()
                .map(|m| (m.line, m.is_match))
                .collect::<Vec<_>>(),
            vec![(2, false), (3, true), (4, false), (5, true), (6, false)]
        );
    }

    #[test]
    fn rejects_invalid_regex_empty_or_oversized_pattern_with_eperm() {
        let lines = sample_lines();
        assert_eq!(
            grep_lines(&lines, &GrepQuery::regex("[unclosed")).unwrap_err().code,
            KernelErrorCode::Eperm
        );
        assert_eq!(
            grep_lines(&lines, &GrepQuery::literal("")).unwrap_err().code,
            KernelErrorCode::Eperm
        );
        assert_eq!(
            grep_lines(&lines, &GrepQuery::literal("a".repeat(257)))
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
    }
}
