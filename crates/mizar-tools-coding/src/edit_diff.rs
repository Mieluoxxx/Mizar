use std::collections::HashSet;
use std::fmt::{self, Write};

use mizar_tools::truncate::truncate_line;
use similar::{DiffTag, TextDiff};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

pub const EDIT_DIFF_MAX_LINES: usize = 80;
pub const EDIT_DIFF_MAX_BYTES: usize = 4 * 1024;
const PREVIEW_MAX_LINES: usize = 15;
const PREVIEW_MAX_LINE_CHARS: usize = 200;
const DIFF_MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOp {
    pub old_text: String,
    pub new_text: String,
    pub replace_all: bool,
}

#[derive(Debug, Clone)]
pub struct TextReplacement<T = String> {
    pub match_index: usize,
    pub match_length: usize,
    pub new_text: T,
}

#[derive(Debug, Clone)]
pub struct AppliedEditsResult {
    pub base_content: String,
    pub new_content: String,
    pub used_fuzzy_match: bool,
    pub replacements_applied: usize,
}

pub fn strip_bom(content: &str) -> (&'static str, &str) {
    if let Some(rest) = content.strip_prefix('\u{FEFF}') {
        ("\u{FEFF}", rest)
    } else {
        ("", content)
    }
}

pub fn detect_line_ending(content: &str) -> &'static str {
    let bytes = content.as_bytes();
    match memchr::memchr(b'\n', bytes) {
        Some(lf) if lf > 0 && bytes[lf - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn map_fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

// Count source bytes, since equivalent spaces can have different UTF-8 widths.
fn matched_space_bytes(
    source: impl Iterator<Item = char>,
    requested: impl Iterator<Item = char>,
) -> usize {
    source
        .zip(requested)
        .take_while(|&(a, b)| a.is_whitespace() && map_fuzzy_char(a) == map_fuzzy_char(b))
        .map(|(ch, _)| ch.len_utf8())
        .sum()
}

pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().map(map_fuzzy_char).collect();
    nfkc.split('\n')
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

struct FuzzyView {
    text: String,
    // Only non-identity spans need a mapping. Empty spans cover trimmed whitespace.
    changes: Vec<(std::ops::Range<usize>, usize)>,
}

impl FuzzyView {
    fn new(content: &str) -> Result<Self, &'static str> {
        let mut text = String::with_capacity(content.len());
        let mut changes = Vec::new();
        let mut offset = 0;
        let mut mapped = String::new();
        for line in content.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            let normalized = normalize_for_fuzzy_match(body);
            let line_start = text.len();
            text.push_str(&normalized);
            let mut cursor = 0;
            // A trailing space can share a grapheme with a preceding Prepend character.
            let visible = body.trim_end();
            let mut clusters = visible.grapheme_indices(true);
            while let Some((i, cluster)) = clusters.next() {
                if cluster.is_ascii() && normalized[cursor..].starts_with(cluster) {
                    cursor += cluster.len();
                    continue;
                }
                // Compatibility normalization can compose adjacent graphemes
                // (e.g. Hangul jamo). Only split at a prefix of the whole line.
                let mut end = i + cluster.len();
                loop {
                    mapped.clear();
                    mapped.extend(body[i..end].nfkc().map(map_fuzzy_char));
                    if normalized[cursor..].starts_with(&mapped) {
                        break;
                    }
                    let (next, part) = clusters.next().ok_or(
                        "Cannot map the fuzzy match safely. Provide the exact original text.",
                    )?;
                    end = next + part.len();
                }
                let start = line_start + cursor;
                if mapped != body[i..end] {
                    changes.push((start..start + mapped.len(), offset + end));
                }
                cursor += mapped.len();
            }
            if visible.len() < body.len() {
                changes.push((text.len()..text.len(), offset + body.len()));
            }
            if line.ends_with('\n') {
                text.push('\n');
            }
            offset += line.len();
        }
        Ok(Self { text, changes })
    }

    fn original_offset(&self, pos: usize, is_start: bool) -> Result<usize, String> {
        // A match ending before a newline must leave trailing spaces untouched.
        let count = self.changes.partition_point(|(range, _)| {
            range.start < pos || (is_start && range.is_empty() && range.start == pos)
        });
        let Some((range, original_end)) = self.changes[..count].last() else {
            return Ok(pos);
        };
        let delta = pos
            .checked_sub(range.end)
            .ok_or("Fuzzy match splits a normalized character. Provide the exact original text.")?;
        Ok(original_end + delta)
    }
}

fn apply_replacements(
    content: &str,
    replacements: &[TextReplacement<impl AsRef<str>>],
) -> Result<String, String> {
    let retained = content.len() - replacements.iter().map(|r| r.match_length).sum::<usize>();
    let size = replacements
        .iter()
        .try_fold(retained, |n, r| n.checked_add(r.new_text.as_ref().len()))
        .ok_or("Replacement size overflow")?;
    let mut result = String::new();
    result.try_reserve_exact(size).map_err(|e| e.to_string())?;
    let mut cursor = 0;
    for rep in replacements {
        let start = rep.match_index;
        result.push_str(&content[cursor..start]);
        result.push_str(rep.new_text.as_ref());
        cursor = start + rep.match_length;
    }
    result.push_str(&content[cursor..]);
    Ok(result)
}

fn extract_tokens(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.insert(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.insert(current);
    }
    tokens
}

fn line_number_at(content: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(content.len());
    memchr::memchr_iter(b'\n', &content.as_bytes()[..clamped]).count() + 1
}

pub fn find_closest_snippet(normalized_content: &str, old_text: &str) -> Option<String> {
    let content_lines: Vec<&str> = normalized_content.split('\n').collect();
    if content_lines.is_empty() || (content_lines.len() == 1 && content_lines[0].is_empty()) {
        return None;
    }

    let format_range = |start: usize, end: usize| -> String {
        let clamped_end = end.min(content_lines.len());
        let clamped_start = start.min(clamped_end);
        let body = (clamped_start..clamped_end)
            .map(|idx| {
                let (short, _) = truncate_line(content_lines[idx], PREVIEW_MAX_LINE_CHARS);
                format!("{}\t{}", idx + 1, short)
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Closest matching region (lines {}-{}):\n{body}",
            clamped_start + 1,
            clamped_end
        )
    };

    if content_lines.len() <= PREVIEW_MAX_LINES {
        return Some(format_range(0, content_lines.len()));
    }

    let old_tokens = extract_tokens(old_text);
    let old_trimmed_lines: Vec<String> = old_text
        .split('\n')
        .map(|l| normalize_for_fuzzy_match(l.trim()))
        .filter(|l| !l.is_empty())
        .collect();

    if old_tokens.is_empty() && old_trimmed_lines.is_empty() {
        return None;
    }

    let window = old_text.split('\n').count().clamp(1, 8);
    let max_start = content_lines.len().saturating_sub(window);
    let mut best_score = 0.0f64;
    let mut best_start = 0usize;

    let norm_content_lines: Vec<String> = content_lines
        .iter()
        .map(|l| normalize_for_fuzzy_match(l.trim()))
        .collect();

    for start in 0..=max_start {
        let end = (start + window).min(content_lines.len());
        let slice_text = content_lines[start..end].join("\n");
        let win_tokens = extract_tokens(&slice_text);

        let token_score = if old_tokens.is_empty() {
            0.0
        } else {
            let hits = old_tokens
                .iter()
                .filter(|t| win_tokens.contains(*t))
                .count();
            hits as f64 / old_tokens.len() as f64
        };

        let line_score = if old_trimmed_lines.is_empty() {
            0.0
        } else {
            let line_hits = old_trimmed_lines
                .iter()
                .filter(|ol| {
                    norm_content_lines[start..end].iter().any(|cl| {
                        !cl.is_empty()
                            && (cl == *ol || cl.contains(ol.as_str()) || ol.contains(cl.as_str()))
                    })
                })
                .count();
            line_hits as f64 / old_trimmed_lines.len() as f64
        };

        let score = 0.65 * token_score + 0.35 * line_score;
        if score > best_score {
            best_score = score;
            best_start = start;
        }
    }

    if best_score < 0.15 {
        return None;
    }

    let ctx_start = best_start.saturating_sub(2);
    let ctx_end = (best_start + window + 2)
        .min(content_lines.len())
        .min(ctx_start + PREVIEW_MAX_LINES);
    Some(format_range(ctx_start, ctx_end))
}

fn edit_label(edit_index: usize, total: usize) -> String {
    if total == 1 {
        "the text".to_string()
    } else {
        format!("edits[{edit_index}]")
    }
}

pub fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[EditOp],
    path: &str,
) -> Result<AppliedEditsResult, String> {
    if edits.is_empty() {
        return Err(format!("No edits provided for {path}."));
    }

    let normalized_edits: Vec<EditOp> = edits
        .iter()
        .map(|e| EditOp {
            old_text: normalize_to_lf(&e.old_text),
            new_text: normalize_to_lf(&e.new_text),
            replace_all: e.replace_all,
        })
        .collect();

    let total = normalized_edits.len();
    let empty_err = |i: usize| {
        if total == 1 {
            format!("oldText must not be empty in {path}.")
        } else {
            format!("edits[{i}].oldText must not be empty in {path}.")
        }
    };
    let not_found_err = |i: usize, old_text: &str| {
        let label = edit_label(i, total);
        let mut msg = format!(
            "Could not find {label} in {path}. The oldText must match exactly including whitespace and newlines."
        );
        if let Some(preview) = find_closest_snippet(normalized_content, old_text) {
            msg.push_str("\n\n");
            msg.push_str(&preview);
        }
        msg
    };
    let multi_err = |i: usize,
                     haystack: &str,
                     first: usize,
                     second: usize,
                     mut rest: std::str::MatchIndices<'_, &str>| {
        let mut first_ten = vec![first, second];
        first_ten.extend(rest.by_ref().take(8).map(|(idx, _)| idx));
        let count = first_ten.len() + rest.count();
        let line_nums: Vec<String> = first_ten
            .iter()
            .map(|&idx| line_number_at(haystack, idx).to_string())
            .collect();
        let suffix = if count > 10 { ", ..." } else { "" };
        format!(
            "Found {count} occurrences of {} in {path} (at lines {}{suffix}). Provide more surrounding context to make it unique, or set replaceAll=true.",
            edit_label(i, total),
            line_nums.join(", ")
        )
    };

    for (i, edit) in normalized_edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(empty_err(i));
        }
    }

    #[derive(Clone)]
    struct Matched {
        edit_index: usize,
        match_index: usize,
        match_length: usize,
    }

    let mut fuzzy_view = None;
    let mut matched = Vec::with_capacity(total);
    for (i, edit) in normalized_edits.iter().enumerate() {
        let mut hits = normalized_content.match_indices(edit.old_text.as_str());
        let needle;
        let mut leading = "";
        let mut trailing = "";
        let (first, space, view, len) = if let Some((first, _)) = hits.next() {
            (first, normalized_content, None, edit.old_text.len())
        } else {
            let view = fuzzy_view
                .get_or_insert_with(|| FuzzyView::new(normalized_content))
                .as_ref()
                .map_err(|err| *err)?;
            needle = normalize_for_fuzzy_match(&edit.old_text);
            if needle.is_empty() {
                return Err(empty_err(i));
            }
            hits = view.text.match_indices(needle.as_str());
            let Some((first, _)) = hits.next() else {
                return Err(not_found_err(i, &edit.old_text));
            };
            // A whitespace-only first line loses its spaces before the first newline.
            if needle.starts_with('\n')
                && let Some((line, _)) = edit.old_text.split_once('\n')
            {
                leading = line;
            }
            let trimmed = edit
                .old_text
                .trim_end_matches(|c: char| c != '\n' && c.is_whitespace());
            trailing = &edit.old_text[trimmed.len()..];
            (first, view.text.as_str(), Some(view), needle.len())
        };
        if !edit.replace_all
            && let Some((second, _)) = hits.next()
        {
            return Err(multi_err(i, space, first, second, hits));
        }
        for idx in std::iter::once(first).chain(hits.map(|(idx, _)| idx)) {
            let (start, end) = if let Some(view) = view {
                let mut start = view.original_offset(idx, true)?;
                let mut end = view.original_offset(idx + len, false)?;
                // Only consume boundary whitespace explicitly present in oldText.
                start -= matched_space_bytes(
                    normalized_content[..start].chars().rev(),
                    leading.chars().rev(),
                );
                end += matched_space_bytes(normalized_content[end..].chars(), trailing.chars());
                (start, end)
            } else {
                (idx, idx + len)
            };
            matched.push(Matched {
                edit_index: i,
                match_index: start,
                match_length: end - start,
            });
        }
    }

    matched.sort_by_key(|m| (m.match_index, m.match_length));
    for pair in matched.windows(2) {
        let prev = &pair[0];
        let curr = &pair[1];
        if prev.match_index + prev.match_length > curr.match_index {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                prev.edit_index, curr.edit_index
            ));
        }
    }

    let replacements_applied = matched.len();
    let raw_replacements: Vec<_> = matched
        .into_iter()
        .map(|m| TextReplacement {
            match_index: m.match_index,
            match_length: m.match_length,
            new_text: normalized_edits[m.edit_index].new_text.as_str(),
        })
        .collect();

    let new_content = apply_replacements(normalized_content, &raw_replacements)?;
    if new_content == normalized_content {
        return Err(if total == 1 {
            format!("No changes made to {path}. The replacement produced identical content.")
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }

    Ok(AppliedEditsResult {
        base_content: normalized_content.to_string(),
        new_content,
        used_fuzzy_match: fuzzy_view.is_some(),
        replacements_applied,
    })
}

struct CompactDiff {
    text: String,
    shown: usize,
    total: usize,
    capped: bool,
    max_lines: usize,
    max_bytes: usize,
}

impl CompactDiff {
    fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            shown: 0,
            total: 0,
            capped: false,
            max_lines,
            max_bytes,
        }
    }
    fn line(&mut self, line: &str) {
        self.total += 1;
        if self.total != self.shown + 1 || self.shown >= self.max_lines {
            return;
        }
        let (short, capped) = truncate_line(line, DIFF_MAX_LINE_CHARS);
        if self.text.len() + usize::from(self.shown != 0) + short.len() > self.max_bytes {
            return;
        }
        if self.shown != 0 {
            self.text.push('\n');
        }
        self.text.push_str(&short);
        self.shown += 1;
        self.capped |= capped;
    }
    fn finish(mut self) -> (String, bool) {
        if self.shown < self.total {
            write!(
                self.text,
                "\n... [diff truncated, showing {} of {} lines]",
                self.shown, self.total
            )
            .unwrap();
            self.capped = true;
        }
        (self.text, self.capped)
    }
}

struct DiffWriter {
    full: String,
    start: usize,
    compact: CompactDiff,
}
impl Write for DiffWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let offset = self.full.len();
        self.full.push_str(text);
        for (i, _) in text.match_indices('\n') {
            let line = &self.full[self.start..offset + i];
            self.compact.line(line.strip_suffix('\r').unwrap_or(line));
            self.start = offset + i + 1;
        }
        Ok(())
    }
}

pub(crate) fn render_diff(
    path: &str,
    old: &str,
    new: &str,
    context: usize,
) -> (String, Option<usize>, (String, bool)) {
    let diff = TextDiff::from_lines(old, new);
    let first = diff
        .ops()
        .iter()
        .find(|op| op.tag() != DiffTag::Equal)
        .map(|op| {
            if op.tag() == DiffTag::Insert {
                op.new_range().start + 1
            } else {
                op.old_range().start + 1
            }
        });
    let mut writer = DiffWriter {
        full: String::new(),
        start: 0,
        compact: CompactDiff::new(EDIT_DIFF_MAX_LINES, EDIT_DIFF_MAX_BYTES),
    };
    write!(
        writer,
        "{}",
        diff.unified_diff()
            .context_radius(context)
            .header(path, path)
    )
    .unwrap();
    if writer.start < writer.full.len() {
        writer.compact.line(&writer.full[writer.start..]);
    }
    (writer.full, first, writer.compact.finish())
}
