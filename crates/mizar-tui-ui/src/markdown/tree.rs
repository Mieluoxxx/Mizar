//! ASCII/Unicode 树形目录导轨解析与键值描述列对齐。

use ratatui::style::Style;

use crate::editor::display_width;
use crate::emphasis::EmphasisConfig;
use crate::theme::Theme;

use super::block::{
    is_horizontal_rule, parse_heading_level, parse_ordered_list, strip_unordered_bullet,
};
use super::inline::{parse_inline_rich, try_parse_strong};
use super::streaming::fence_opener;
use super::table::{is_table_pair, spans_display_width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeKind {
    Branch { depth: usize, is_open: bool },
    RailLine,
}

pub(super) struct ParsedTreeLine {
    pub(super) prefix: String,
    pub(super) rest: String,
    pub(super) kind: TreeKind,
    pub(super) ancestor_rails: Vec<bool>,
}

fn is_box_border_continuation(ch: char) -> bool {
    matches!(ch, '─' | '┼' | '┬' | '┴' | '┤' | '┐' | '┘' | '═')
}

pub(super) fn match_tree_branch_token(s: &str) -> Option<(usize, bool)> {
    for (tok, is_open) in [("├──", true), ("└──", false), ("├─", true), ("└─", false)]
    {
        if let Some(after) = s.strip_prefix(tok) {
            if after.chars().next().is_some_and(is_box_border_continuation) {
                return None;
            }
            return Some((tok.len(), is_open));
        }
    }
    None
}

/// 解析行首树线前缀（支持 `├──` / `└──` / `├─` / `└─` 及嵌套 `│  `）。
pub(super) fn split_tree_prefix_raw(s: &str) -> Option<(usize, Vec<bool>, TreeKind, usize)> {
    let mut pos = 0usize;
    let mut ancestor_rails: Vec<bool> = Vec::new();

    loop {
        let sp_start = pos;
        while pos < s.len() && s.as_bytes()[pos] == b' ' {
            pos += 1;
        }
        let spaces = pos - sp_start;
        let push_closed_gap = |rails: &mut Vec<bool>, sp: usize| {
            let count = if rails.is_empty() && sp >= 2 {
                (sp + 1) / 3
            } else if !rails.is_empty() && sp >= 5 {
                (sp - 2) / 3
            } else {
                0
            };
            rails.extend(std::iter::repeat_n(false, count));
        };

        if let Some(after_bar) = s[pos..].strip_prefix('│') {
            push_closed_gap(&mut ancestor_rails, spaces);
            ancestor_rails.push(true);
            pos += '│'.len_utf8();
            let trailing_start = pos;
            while pos < s.len() && s.as_bytes()[pos] == b' ' {
                pos += 1;
            }
            let after_spaces = pos - trailing_start;
            let rest_preview = after_bar.trim_start_matches(' ');
            if !rest_preview.starts_with('│') && match_tree_branch_token(rest_preview).is_none() {
                return Some((pos, ancestor_rails, TreeKind::RailLine, pos));
            }
            // 若紧跟的是另一层 `│` 或 `├──`/`└──`，把多出的空白组折算为闭合层
            push_closed_gap(&mut ancestor_rails, after_spaces);
            continue;
        }

        if let Some((tok_len, is_open)) = match_tree_branch_token(&s[pos..]) {
            push_closed_gap(&mut ancestor_rails, spaces);
            pos += tok_len;
            while pos < s.len() && s.as_bytes()[pos] == b' ' {
                pos += 1;
            }
            let depth = ancestor_rails.len();
            return Some((
                pos,
                ancestor_rails,
                TreeKind::Branch { depth, is_open },
                pos,
            ));
        }

        return None;
    }
}

/// 识别树形行（兼容模型习惯性把整行写成 `**├── ...**` 或 `**│  ├── ...**` 的情况）。
pub(super) fn parse_tree_line(raw_line: &str) -> Option<ParsedTreeLine> {
    if let Some((pref_end, rails, kind, rest_start)) = split_tree_prefix_raw(raw_line) {
        return Some(ParsedTreeLine {
            prefix: raw_line[..pref_end].to_string(),
            rest: raw_line[rest_start..].to_string(),
            kind,
            ancestor_rails: rails,
        });
    }

    let leading_ws = raw_line.len() - raw_line.trim_start_matches(' ').len();
    let after_ws = &raw_line[leading_ws..];
    for delim in ["**", "__"] {
        if after_ws.starts_with(delim)
            && let Some((inner, close_end)) = try_parse_strong(after_ws, 0, delim)
            && let Some((pref_end, rails, kind, rest_start)) = split_tree_prefix_raw(&inner)
        {
            let prefix = format!("{}{}", &raw_line[..leading_ws], &inner[..pref_end]);
            let inner_rest = &inner[rest_start..];
            let after_strong = &after_ws[close_end..];
            let rest = if inner_rest.is_empty() {
                after_strong.trim_start().to_string()
            } else {
                format!("{delim}{inner_rest}{delim}{after_strong}")
            };
            return Some(ParsedTreeLine {
                prefix,
                rest,
                kind,
                ancestor_rails: rails,
            });
        }
    }

    None
}

pub(super) fn update_tree_rails(
    tree_rails: &mut Vec<bool>,
    depth: usize,
    ancestor_rails: &[bool],
    is_open: bool,
) {
    let mut next = Vec::with_capacity(depth + 1);
    for d in 0..depth {
        let open = ancestor_rails.get(d).copied() == Some(true)
            || tree_rails.get(d).copied().unwrap_or(false);
        next.push(open);
    }
    next.push(is_open);
    *tree_rails = next;
}

pub(super) fn tree_child_guide(rails: &[bool]) -> String {
    let mut s = String::with_capacity(rails.len() * 3);
    for &open in rails {
        s.push_str(if open { "│  " } else { "   " });
    }
    s
}

pub(super) fn tree_branch_cont_guide(rails: &[bool], prefix: &str) -> String {
    let outer_count = rails.len().saturating_sub(1);
    let mut s = tree_child_guide(&rails[..outer_count]);
    let used = display_width(&s);
    let target = display_width(prefix);
    if target > used {
        s.push_str(&" ".repeat(target - used));
    }
    s
}

pub(super) fn active_tree_blank_guide(
    lines: &[&str],
    j: usize,
    tree_rails: &[bool],
) -> Option<String> {
    let next = lines.get(j)?;
    let next_trimmed = next.trim_start();
    if fence_opener(next_trimmed).is_some()
        || (j + 1 < lines.len() && is_table_pair(next, lines[j + 1]))
        || is_horizontal_rule(next_trimmed)
        || parse_heading_level(next_trimmed).is_some()
        || next_trimmed.starts_with("> ")
    {
        return None;
    }
    if let Some(next_tree) = parse_tree_line(next) {
        let limit = match next_tree.kind {
            TreeKind::Branch { depth, .. } => (depth + 1).min(tree_rails.len()),
            TreeKind::RailLine => tree_rails.len(),
        };
        let guide = tree_child_guide(&tree_rails[..limit]);
        return Some(guide.trim_end().to_string());
    }
    let has_open_rail = tree_rails.iter().any(|&o| o);
    if has_open_rail
        && (strip_unordered_bullet(next_trimmed).is_some()
            || parse_ordered_list(next_trimmed).is_some()
            || next.len() - next_trimmed.len() >= 2)
    {
        return Some(tree_child_guide(tree_rails).trim_end().to_string());
    }
    None
}

pub(super) fn compute_key_desc_align_run(
    lines: &[&str],
    start: usize,
    tree_rails: &[bool],
    max_width: usize,
    base_style: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> (usize, Option<usize>) {
    let Some(first_raw) = lines.get(start) else {
        return (start, None);
    };
    let first_tree = parse_tree_line(first_raw);
    let first_is_rail = first_tree
        .as_ref()
        .is_some_and(|t| matches!(t.kind, TreeKind::RailLine));
    let first_indent = first_raw.len() - first_raw.trim_start().len();
    let first_rail_prefix = first_tree.as_ref().map(|t| t.prefix.as_str()).unwrap_or("");

    let mut end = start;
    let (mut min_w, mut max_w) = (usize::MAX, 0);
    while end < lines.len() {
        let line = lines[end];
        if line.trim().is_empty() {
            break;
        }
        let tree_opt = parse_tree_line(line);
        let rest_opt = match (&tree_opt, first_is_rail) {
            (Some(t), true)
                if matches!(t.kind, TreeKind::RailLine) && t.prefix == first_rail_prefix =>
            {
                strip_unordered_bullet(t.rest.trim_start())
            }
            (None, false) => {
                let tr = line.trim_start();
                if line.len() - tr.len() == first_indent {
                    strip_unordered_bullet(tr)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(rest) = rest_opt else {
            break;
        };
        let Some((key_raw, tail_raw)) = rest.split_once(" — ") else {
            return (end + 1, None);
        };
        if tail_raw.trim().is_empty() {
            return (end + 1, None);
        }
        let key_spans = parse_inline_rich(key_raw, base_style, theme, emphasis, true);
        let kw = spans_display_width(&key_spans);
        if kw == 0 || kw > 24 {
            return (end + 1, None);
        }
        min_w = min_w.min(kw);
        max_w = max_w.max(kw);
        end += 1;
    }

    if end - start < 2 {
        return (start + 1, None);
    }
    let guide_w = if first_is_rail {
        display_width(first_rail_prefix)
    } else if !tree_rails.is_empty() {
        tree_rails.len() * 3
    } else {
        first_indent.min(8)
    };
    if max_w - min_w > 20 || guide_w + 2 + max_w + 6 > max_width {
        return (end, None);
    }
    (end, Some(max_w))
}
