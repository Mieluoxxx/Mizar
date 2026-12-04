//! `edit` 工具的精确/模糊多 hunk 匹配、BOM 与换行保留、原子重叠检查、紧凑 diff 与近邻预览。

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::{self, Write};

use mizar_tools::truncate::truncate_line;
use similar::{DiffTag, TextDiff};
use unicode_normalization::UnicodeNormalization;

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
    let crlf_idx = content.find("\r\n");
    let lf_idx = content.find('\n');
    match (crlf_idx, lf_idx) {
        (None, _) => "\n",
        (Some(_), None) => "\r\n",
        (Some(crlf), Some(lf)) => {
            if crlf <= lf {
                "\r\n"
            } else {
                "\n"
            }
        }
    }
}

pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

fn map_fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

/// 模糊匹配归一化：NFKC 归一化 + 按行去除行尾空白 + Unicode 弯引号/破折号/特殊空格转 ASCII。
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().map(map_fuzzy_char).collect();
    nfkc.split('\n')
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
}

fn split_line_spans(content: &str) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (idx, _) in content.match_indices('\n') {
        let end = idx + 1;
        spans.push(LineSpan { start, end });
        start = end;
    }
    if start < content.len() {
        spans.push(LineSpan {
            start,
            end: content.len(),
        });
    }
    spans
}

fn get_replacement_line_range(
    lines: &[LineSpan],
    rep: &TextReplacement<impl AsRef<str>>,
) -> Result<(usize, usize), String> {
    let start = lines.partition_point(|line| line.end <= rep.match_index);
    let end = lines.partition_point(|line| line.end < rep.match_index + rep.match_length);
    if end >= lines.len() {
        return Err("Replacement range is outside the base content.".into());
    }
    Ok((start, end + 1))
}

fn apply_replacements(
    content: &str,
    replacements: &[TextReplacement<impl AsRef<str>>],
    offset: usize,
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
        let start = rep.match_index - offset;
        result.push_str(&content[cursor..start]);
        result.push_str(rep.new_text.as_ref());
        cursor = start + rep.match_length;
    }
    result.push_str(&content[cursor..]);
    Ok(result)
}

fn widen_replacements_to_lines<'a>(
    original_content: &str,
    base_content: &str,
    replacements: Vec<TextReplacement<Cow<'a, str>>>,
) -> Result<Vec<TextReplacement<Cow<'a, str>>>, String> {
    let original_lines = split_line_spans(original_content);
    let base_lines = split_line_spans(base_content);
    if original_lines.len() != base_lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .into(),
        );
    }

    struct Group<'a> {
        start_line: usize,
        end_line: usize,
        replacements: Vec<TextReplacement<Cow<'a, str>>>,
    }

    let mut groups: Vec<Group> = Vec::new();
    for rep in replacements {
        let (start_line, end_line) = get_replacement_line_range(&base_lines, &rep)?;
        if let Some(cur) = groups.last_mut()
            && start_line < cur.end_line
        {
            cur.end_line = cur.end_line.max(end_line);
            cur.replacements.push(rep);
            continue;
        }
        groups.push(Group {
            start_line,
            end_line,
            replacements: vec![rep],
        });
    }

    groups
        .into_iter()
        .map(|g| {
            let base_start = base_lines[g.start_line].start;
            let base_end = base_lines[g.end_line - 1].end;
            let orig_start = original_lines[g.start_line].start;
            let orig_end = original_lines[g.end_line - 1].end;
            let rewritten = apply_replacements(
                &base_content[base_start..base_end],
                &g.replacements,
                base_start,
            )?;
            Ok(TextReplacement {
                match_index: orig_start,
                match_length: orig_end - orig_start,
                new_text: Cow::Owned(rewritten),
            })
        })
        .collect()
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
    content[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

/// 匹配失败时定位最相近的行区段预览（`<line>\t<text>` 格式），辅助模型快速修正 `oldText`。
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
    for (i, edit) in normalized_edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(if total == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{i}].oldText must not be empty in {path}.")
            });
        }
    }

    #[derive(Clone)]
    struct Matched {
        edit_index: usize,
        match_index: usize,
        match_length: usize,
    }

    // 优先在单遍精确扫描中直接收集命中，全部精确命中时免去第二遍全文匹配；
    // 若任意段精确未命中但可经模糊归一化命中，则整体切换至模糊归一化视图保持多段坐标一致。
    let mut fuzzy_view = None;
    let mut need_fuzzy = false;
    let mut matched: Vec<Matched> = Vec::with_capacity(total);
    let mut first_exact_err: Option<String> = None;

    for (i, edit) in normalized_edits.iter().enumerate() {
        let mut hits = normalized_content
            .match_indices(&edit.old_text)
            .map(|(idx, _)| idx);
        let Some(first) = hits.next() else {
            let fuzzy_content =
                fuzzy_view.get_or_insert_with(|| normalize_for_fuzzy_match(normalized_content));
            let fuzzy_old = normalize_for_fuzzy_match(&edit.old_text);
            if !fuzzy_old.is_empty() && fuzzy_content.contains(&fuzzy_old) {
                need_fuzzy = true;
                break;
            }
            if first_exact_err.is_none() {
                let label = edit_label(i, total);
                let mut msg = format!(
                    "Could not find {label} in {path}. The oldText must match exactly including whitespace and newlines."
                );
                if let Some(preview) = find_closest_snippet(normalized_content, &edit.old_text) {
                    msg.push_str("\n\n");
                    msg.push_str(&preview);
                }
                first_exact_err = Some(msg);
            }
            continue;
        };

        if first_exact_err.is_some() {
            continue;
        }

        if !edit.replace_all
            && let Some(second) = hits.next()
        {
            let mut first_ten = vec![first, second];
            first_ten.extend(hits.by_ref().take(8));
            let count = first_ten.len() + hits.count();
            let line_nums: Vec<String> = first_ten
                .iter()
                .take(10)
                .map(|&idx| line_number_at(normalized_content, idx).to_string())
                .collect();
            let suffix = if count > 10 { ", ..." } else { "" };
            let label = edit_label(i, total);
            first_exact_err = Some(format!(
                "Found {} occurrences of {label} in {path} (at lines {}{suffix}). Provide more surrounding context to make it unique, or set replaceAll=true.",
                count,
                line_nums.join(", ")
            ));
            continue;
        }

        for idx in std::iter::once(first).chain(hits) {
            matched.push(Matched {
                edit_index: i,
                match_index: idx,
                match_length: edit.old_text.len(),
            });
        }
    }

    let search_space = if need_fuzzy {
        matched.clear();
        let fuzzy_space = fuzzy_view.as_deref().unwrap();
        for (i, edit) in normalized_edits.iter().enumerate() {
            let needle = normalize_for_fuzzy_match(&edit.old_text);
            if needle.is_empty() {
                return Err(if total == 1 {
                    format!("oldText must not be empty in {path}.")
                } else {
                    format!("edits[{i}].oldText must not be empty in {path}.")
                });
            }

            let mut hits = fuzzy_space.match_indices(&needle).map(|(idx, _)| idx);
            let Some(first) = hits.next() else {
                let label = edit_label(i, total);
                let mut msg = format!(
                    "Could not find {label} in {path}. The oldText must match exactly including whitespace and newlines."
                );
                if let Some(preview) = find_closest_snippet(normalized_content, &edit.old_text) {
                    msg.push_str("\n\n");
                    msg.push_str(&preview);
                }
                return Err(msg);
            };

            if !edit.replace_all
                && let Some(second) = hits.next()
            {
                let mut first_ten = vec![first, second];
                first_ten.extend(hits.by_ref().take(8));
                let count = first_ten.len() + hits.count();
                let line_nums: Vec<String> = first_ten
                    .iter()
                    .take(10)
                    .map(|&idx| line_number_at(fuzzy_space, idx).to_string())
                    .collect();
                let suffix = if count > 10 { ", ..." } else { "" };
                let label = edit_label(i, total);
                return Err(format!(
                    "Found {} occurrences of {label} in {path} (at lines {}{suffix}). Provide more surrounding context to make it unique, or set replaceAll=true.",
                    count,
                    line_nums.join(", ")
                ));
            }

            for idx in std::iter::once(first).chain(hits) {
                matched.push(Matched {
                    edit_index: i,
                    match_index: idx,
                    match_length: needle.len(),
                });
            }
        }
        fuzzy_space
    } else {
        if let Some(err) = first_exact_err {
            return Err(err);
        }
        normalized_content
    };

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
            new_text: Cow::Borrowed(normalized_edits[m.edit_index].new_text.as_str()),
        })
        .collect();

    let final_replacements = if need_fuzzy {
        widen_replacements_to_lines(normalized_content, search_space, raw_replacements)?
    } else {
        raw_replacements
    };

    let new_content = apply_replacements(normalized_content, &final_replacements, 0)?;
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
        used_fuzzy_match: need_fuzzy,
        replacements_applied,
    })
}

pub fn generate_diff(
    path: &str,
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> (String, Option<usize>) {
    let (full, line, _) = render_diff(path, old_content, new_content, context_lines);
    (full, line)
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

pub fn format_compact_diff(
    unified_diff: &str,
    max_lines: usize,
    max_bytes: usize,
) -> (String, bool) {
    if unified_diff.trim().is_empty() {
        return (String::new(), false);
    }
    let mut compact = CompactDiff::new(max_lines, max_bytes);
    for line in unified_diff.lines() {
        compact.line(line);
    }
    compact.finish()
}
