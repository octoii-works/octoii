//! Parsed, bounded inputs for on-demand unified diffs.

use octoii_core::{ArtifactPointer, FileEdit, FilePatch};

use crate::{HostError, Result};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PatchDocument {
    pub base: String,
    pub branch_hint: Option<String>,
    pub files: Vec<PatchFile>,
    pub total_additions: u32,
    pub total_deletions: u32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PatchFile {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub hunks: Vec<PatchHunk>,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatchHunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub heading: String,
    pub lines: Vec<PatchLine>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PatchLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatchLine {
    pub kind: PatchLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
    pub no_newline: bool,
}

pub fn parse_unified_patch(
    base: String,
    branch_hint: Option<String>,
    text: &str,
) -> Result<PatchDocument> {
    if text.len() > ArtifactPointer::MAX_BYTES || text.contains('\0') {
        return Err(HostError::InvalidPatch);
    }
    let mut document = PatchDocument {
        base,
        branch_hint,
        ..PatchDocument::default()
    };
    let mut file = None;
    let mut hunk = None;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(active) = &mut hunk {
            let active: &mut HunkReader = active;
            if !active.done() || line == "\\ No newline at end of file" {
                active.push(line)?;
                continue;
            }
            file.as_mut()
                .ok_or(HostError::InvalidPatch)
                .map(|file: &mut PatchFile| {
                    file.hunks.push(hunk.take().expect("hunk was active").hunk);
                })?;
        }
        if let Some(paths) = line.strip_prefix("diff --git ") {
            push_file(&mut document, file.take());
            let (old, new) = git_pair(paths)?;
            file = Some(PatchFile {
                old_path: old,
                new_path: new,
                ..PatchFile::default()
            });
        } else if let Some(old) = line.strip_prefix("--- ") {
            let new = lines
                .next()
                .and_then(|line| line.strip_prefix("+++ "))
                .ok_or(HostError::InvalidPatch)?;
            if file.as_ref().is_some_and(|file| !file.hunks.is_empty()) {
                push_file(&mut document, file.take());
            }
            let current = file.get_or_insert_with(PatchFile::default);
            current.old_path = header_path(old)?;
            current.new_path = header_path(new)?;
        } else if line.starts_with("@@ ") {
            if file.is_none() {
                return Err(HostError::InvalidPatch);
            }
            hunk = Some(HunkReader::new(line)?);
        } else if let Some(path) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("copy from "))
        {
            file.as_mut().ok_or(HostError::InvalidPatch)?.old_path = Some(git_path(path)?);
        } else if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            file.as_mut().ok_or(HostError::InvalidPatch)?.new_path = Some(git_path(path)?);
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.as_mut().ok_or(HostError::InvalidPatch)?.binary = true;
        } else if !line.is_empty()
            && !file.as_ref().is_some_and(|file| file.binary)
            && ![
                "index ",
                "old mode ",
                "new mode ",
                "deleted file mode ",
                "new file mode ",
                "similarity index ",
                "dissimilarity index ",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            return Err(HostError::InvalidPatch);
        }
    }
    if let Some(active) = hunk {
        if !active.done() {
            return Err(HostError::InvalidPatch);
        }
        file.as_mut()
            .ok_or(HostError::InvalidPatch)?
            .hunks
            .push(active.hunk);
    }
    push_file(&mut document, file);
    Ok(document)
}

fn push_file(document: &mut PatchDocument, file: Option<PatchFile>) {
    if let Some(mut file) = file {
        for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
            file.additions += u32::from(line.kind == PatchLineKind::Added);
            file.deletions += u32::from(line.kind == PatchLineKind::Removed);
        }
        document.total_additions += file.additions;
        document.total_deletions += file.deletions;
        document.files.push(file);
    }
}

struct HunkReader {
    hunk: PatchHunk,
    old: u32,
    new: u32,
}

impl HunkReader {
    fn new(header: &str) -> Result<Self> {
        let (ranges, heading) = header
            .strip_prefix("@@ ")
            .and_then(|body| body.split_once(" @@"))
            .ok_or(HostError::InvalidPatch)?;
        let (old, new) = ranges.split_once(' ').ok_or(HostError::InvalidPatch)?;
        let (old_start, old_count) = range(old, '-')?;
        let (new_start, new_count) = range(new, '+')?;
        Ok(Self {
            hunk: PatchHunk {
                old_start,
                old_count,
                new_start,
                new_count,
                heading: heading.trim_start().into(),
                lines: vec![],
            },
            old: 0,
            new: 0,
        })
    }

    fn done(&self) -> bool {
        self.old == self.hunk.old_count && self.new == self.hunk.new_count
    }

    fn push(&mut self, line: &str) -> Result<()> {
        if line == "\\ No newline at end of file" {
            let previous = self.hunk.lines.last_mut().ok_or(HostError::InvalidPatch)?;
            previous.no_newline = true;
            return Ok(());
        }
        let kind = match line.as_bytes().first() {
            Some(b' ') => PatchLineKind::Context,
            Some(b'+') => PatchLineKind::Added,
            Some(b'-') => PatchLineKind::Removed,
            _ => return Err(HostError::InvalidPatch),
        };
        let old_line = (kind != PatchLineKind::Added).then(|| self.hunk.old_start + self.old);
        let new_line = (kind != PatchLineKind::Removed).then(|| self.hunk.new_start + self.new);
        self.old += u32::from(old_line.is_some());
        self.new += u32::from(new_line.is_some());
        if self.old > self.hunk.old_count || self.new > self.hunk.new_count {
            return Err(HostError::InvalidPatch);
        }
        self.hunk.lines.push(PatchLine {
            kind,
            old_line,
            new_line,
            text: line[1..].into(),
            no_newline: false,
        });
        Ok(())
    }
}

fn range(text: &str, sign: char) -> Result<(u32, u32)> {
    let range = text.strip_prefix(sign).ok_or(HostError::InvalidPatch)?;
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    let start: u32 = start.parse().map_err(|_| HostError::InvalidPatch)?;
    let count: u32 = count.parse().map_err(|_| HostError::InvalidPatch)?;
    if start.checked_add(count).is_none() || start == 0 && count != 0 {
        return Err(HostError::InvalidPatch);
    }
    Ok((start, count))
}

fn header_path(text: &str) -> Result<Option<String>> {
    let name = git_path(text.split_once('\t').map_or(text, |(path, _)| path))?;
    Ok((name != "/dev/null").then(|| {
        name.strip_prefix("a/")
            .or_else(|| name.strip_prefix("b/"))
            .unwrap_or(&name)
            .to_owned()
    }))
}

fn git_pair(text: &str) -> Result<(Option<String>, Option<String>)> {
    let split = if text.starts_with('"') {
        // A Git quoted path may contain escaped quotes.
        let mut escaped = false;
        text.char_indices().skip(1).find_map(|(i, ch)| {
            if ch == '"' && !escaped {
                return Some(i + 1);
            }
            escaped = ch == '\\' && !escaped;
            None
        })
    } else {
        text.find(" b/").or_else(|| text.find(" \"b/"))
    }
    .ok_or(HostError::InvalidPatch)?;
    Ok((
        header_path(&text[..split])?,
        header_path(text[split..].trim_start())?,
    ))
}

fn git_path(text: &str) -> Result<String> {
    if !text.starts_with('"') {
        return Ok(text.to_owned());
    }
    let body = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or(HostError::InvalidPatch)?;
    let mut bytes = body.bytes();
    let mut decoded = Vec::with_capacity(body.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'\\' {
            match bytes.next().ok_or(HostError::InvalidPatch)? {
                b'\\' => b'\\',
                b'"' => b'"',
                b't' => b'\t',
                b'n' => b'\n',
                b'r' => b'\r',
                a @ b'0'..=b'3' => {
                    let mut value = a - b'0';
                    for _ in 0..2 {
                        let digit = bytes
                            .next()
                            .filter(|digit| (b'0'..=b'7').contains(digit))
                            .ok_or(HostError::InvalidPatch)?;
                        value = value * 8 + digit - b'0';
                    }
                    value
                }
                _ => return Err(HostError::InvalidPatch),
            }
        } else {
            byte
        });
    }
    String::from_utf8(decoded).map_err(|_| HostError::InvalidPatch)
}

/// Build a lightweight hunk for a provider's before/after representation.
pub fn patch_from_file_edit(edit: &FileEdit) -> PatchFile {
    let mut file = PatchFile {
        old_path: edit.previous_path.clone().or_else(|| {
            edit.patch
                .as_ref()
                .is_none_or(|patch| patch.before.is_some())
                .then(|| edit.path.clone())
        }),
        new_path: Some(edit.path.clone()),
        ..PatchFile::default()
    };
    if let Some(FilePatch { before, after }) = &edit.patch {
        let old: Vec<_> = before
            .as_deref()
            .unwrap_or_default()
            .split_inclusive('\n')
            .collect();
        let new: Vec<_> = after.split_inclusive('\n').collect();
        let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(new[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let old = &old[prefix..old.len() - suffix];
        let new = &new[prefix..new.len() - suffix];
        file.deletions = old.len() as u32;
        file.additions = new.len() as u32;
        if old.is_empty() && new.is_empty() {
            return file;
        }
        let changed = |rows: &[&str], added| {
            rows.iter()
                .enumerate()
                .map(move |(offset, line)| {
                    let line_no = (prefix + offset + 1) as u32;
                    PatchLine {
                        kind: if added {
                            PatchLineKind::Added
                        } else {
                            PatchLineKind::Removed
                        },
                        old_line: (!added).then_some(line_no),
                        new_line: added.then_some(line_no),
                        text: line.strip_suffix('\n').unwrap_or(line).into(),
                        no_newline: !line.ends_with('\n'),
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut lines = changed(old, false);
        lines.extend(changed(new, true));
        file.hunks.push(PatchHunk {
            old_start: prefix as u32 + u32::from(!old.is_empty()),
            old_count: file.deletions,
            new_start: prefix as u32 + u32::from(!new.is_empty()),
            new_count: file.additions,
            heading: String::new(),
            lines,
        });
    }
    file
}
