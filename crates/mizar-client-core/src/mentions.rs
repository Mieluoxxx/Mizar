use std::collections::HashSet;

pub const FILE_MENTIONS_SOURCE: &str = "file-mentions";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionToken {
    pub start: usize,
    pub end: usize,
    pub path: String,
    pub literal: Option<String>,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCaret {
    pub start: usize,
    pub end: usize,
    pub path_end: usize,
    pub query: String,
    pub is_quoted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionCandidateKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    pub path: String,
    pub name: String,
    pub kind: MentionCandidateKind,
}

pub fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '．'
            | '：'
            | '；'
            | '！'
            | '？'
            | '（'
            | '）'
            | '［'
            | '］'
            | '｛'
            | '｝'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '、'
            | '…'
            | '—'
    )
}

pub fn is_opening_wrapper(ch: char) -> bool {
    matching_closer(ch).is_some()
}

pub fn matching_closer(opener: char) -> Option<char> {
    match opener {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        '`' => Some('`'),
        '"' => Some('"'),
        '\'' => Some('\''),
        _ => None,
    }
}

pub fn is_mention_boundary_char(ch: char) -> bool {
    ch.is_whitespace() || is_opening_wrapper(ch) || is_cjk_punctuation(ch)
}

fn is_unquoted_token_stop(ch: char) -> bool {
    ch.is_whitespace() || is_cjk_punctuation(ch)
}

fn has_mention_boundary(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(is_mention_boundary_char)
}

pub fn split_line_suffix(raw: &str) -> Option<(&str, usize, usize)> {
    let (path, rest) = raw.rsplit_once("#L")?;
    if path.is_empty() || rest.is_empty() {
        return None;
    }
    let parse_digits = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<usize>().ok())
            .flatten()
    };
    let (start_line, end_line) = match rest.split_once('-') {
        Some((a, b)) => (parse_digits(a)?, parse_digits(b)?),
        None => {
            let s = parse_digits(rest)?;
            (s, s)
        }
    };
    (start_line >= 1 && end_line >= start_line).then_some((path, start_line, end_line))
}

fn trim_unmatched_closer(
    text: &str,
    token_start: usize,
    end: usize,
    opener: Option<char>,
) -> usize {
    let Some(open_char) = opener else {
        return end;
    };
    let Some(closer) = matching_closer(open_char) else {
        return end;
    };
    let slice = &text[token_start..end];
    if slice.ends_with(closer)
        && (open_char == closer
            || slice.chars().filter(|&c| c == closer).count()
                > slice.chars().filter(|&c| c == open_char).count())
    {
        end - closer.len_utf8()
    } else {
        end
    }
}

fn scan_unquoted_end(text: &str, after_at: usize, opener: Option<char>) -> usize {
    let end = text[after_at..]
        .char_indices()
        .find(|&(_, ch)| is_unquoted_token_stop(ch))
        .map_or(text.len(), |(rel, _)| after_at + rel);
    trim_unmatched_closer(text, after_at, end, opener)
}

pub fn extract_mentions(text: &str) -> Vec<MentionToken> {
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();
    let mut index = 0usize;

    while index < text.len() {
        let Some(rel) = text[index..].find('@') else {
            break;
        };
        let at = index + rel;
        index = at + 1;

        let prev_char = text[..at].chars().next_back();
        if prev_char.is_some_and(|ch| !is_mention_boundary_char(ch)) {
            continue;
        }
        let opener = prev_char.filter(|&ch| is_opening_wrapper(ch));

        if text[at + 1..].starts_with('"') {
            let body_start = at + 2;
            let Some(close_rel) = text[body_start..].find(['"', '\n']) else {
                continue;
            };
            let close = body_start + close_rel;
            if text.as_bytes()[close] != b'"' {
                continue;
            }
            let quoted = &text[body_start..close];
            let mut end = close + 1;
            let mut line_range: Option<(usize, usize)> = None;
            let mut literal: Option<String> = None;

            if !quoted.is_empty() && text[end..].starts_with('#') {
                let tail_end = scan_unquoted_end(text, end, opener);
                let tail = &text[end..tail_end];
                let combined = format!("{quoted}{tail}");
                if let Some((stripped, s, e)) = split_line_suffix(&combined)
                    && stripped == quoted
                {
                    line_range = Some((s, e));
                    literal = Some(combined);
                    end = tail_end;
                }
            }

            let key = &text[at..end];
            if !quoted.is_empty() && seen.insert(key) {
                tokens.push(MentionToken {
                    start: at,
                    end,
                    path: quoted.to_string(),
                    literal,
                    start_line: line_range.map(|r| r.0),
                    end_line: line_range.map(|r| r.1),
                });
            }
            index = end;
            continue;
        }

        let end = scan_unquoted_end(text, at + 1, opener);
        let raw = &text[at + 1..end];
        if raw.is_empty() || raw.starts_with('@') {
            continue;
        }
        if !seen.insert(raw) {
            index = end;
            continue;
        }
        let (path, literal, start_line, end_line) = match split_line_suffix(raw) {
            Some((stripped, s, e)) => (
                stripped.to_string(),
                Some(raw.to_string()),
                Some(s),
                Some(e),
            ),
            None => (raw.to_string(), None, None, None),
        };
        tokens.push(MentionToken {
            start: at,
            end,
            path,
            literal,
            start_line,
            end_line,
        });
        index = end;
    }

    tokens
}

pub fn mention_at_caret(text: &str, cursor: usize) -> Option<MentionCaret> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let line_end = text[cursor..]
        .find('\n')
        .map(|p| cursor + p)
        .unwrap_or(text.len());

    if let Some(rel_at_quote) = text[line_start..cursor].rfind("@\"") {
        let at = line_start + rel_at_quote;
        if has_mention_boundary(text, at) {
            let body_start = at + 2;
            let close_opt = text[body_start..line_end].find('"').map(|p| body_start + p);
            let quoted_bounds = match close_opt {
                None => Some((line_end, line_end)),
                Some(close) if cursor <= close => {
                    let mut end = close + 1;
                    let opener = text[..at]
                        .chars()
                        .next_back()
                        .filter(|&c| is_opening_wrapper(c));
                    if text[end..line_end].starts_with('#') {
                        let tail_end = scan_unquoted_end(text, end, opener);
                        let combined =
                            format!("{}{}", &text[body_start..close], &text[end..tail_end]);
                        if split_line_suffix(&combined).is_some() {
                            end = tail_end;
                        }
                    }
                    Some((end, close + 1))
                }
                Some(_) => None,
            };
            if let Some((end, path_end)) = quoted_bounds {
                return Some(MentionCaret {
                    start: at,
                    end,
                    path_end,
                    query: text[body_start..cursor].to_string(),
                    is_quoted: true,
                });
            }
        }
    }

    let token_left = text[line_start..cursor]
        .char_indices()
        .rev()
        .find(|&(_, ch)| is_unquoted_token_stop(ch))
        .map_or(line_start, |(idx, ch)| line_start + idx + ch.len_utf8());

    let mut at = token_left;
    let mut opener: Option<char> = None;
    for (rel, ch) in text[token_left..cursor].char_indices() {
        if ch == '@' {
            at = token_left + rel;
            break;
        }
        if is_opening_wrapper(ch) {
            opener = Some(ch);
            continue;
        }
        return None;
    }
    if !text[at..].starts_with('@') || text[at + 1..].starts_with('"') {
        return None;
    }

    if !has_mention_boundary(text, at) {
        return None;
    }

    let end = scan_unquoted_end(text, at + 1, opener).min(line_end);
    if cursor > end {
        return None;
    }
    let raw = &text[at + 1..end];
    if raw.starts_with('@') {
        return None;
    }

    let path_end = match split_line_suffix(raw) {
        Some((stripped, _, _)) => at + 1 + stripped.len(),
        None => end,
    };
    if cursor > path_end {
        return None;
    }

    Some(MentionCaret {
        start: at,
        end,
        path_end,
        query: text[at + 1..cursor].to_string(),
        is_quoted: false,
    })
}

pub fn is_path_like_query(query: &str) -> bool {
    let is_windows_drive = matches!(
        query.as_bytes(),
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic()
    );
    query.starts_with(['.', '~', '/']) || query.contains(['/', '\\']) || is_windows_drive
}

fn word_separator(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '_' | '-' | '.' | ' ')
}

#[derive(Default)]
struct Alignment {
    score: i32,
    last: Option<usize>,
    streak: i32,
}

impl Alignment {
    fn matched(&mut self, pos: usize, word_start: bool) {
        self.score += 16 + if word_start { 22 } else { 0 };
        if let Some(prev) = self.last {
            if pos == prev + 1 {
                self.streak += 1;
                self.score += 14 + self.streak * 4;
            } else {
                self.streak = 0;
                self.score -= (pos - prev - 1) as i32 * 2;
            }
        }
        self.last = Some(pos);
    }
}

fn subsequence_score_single(needle: &str, haystack: &str) -> Option<i32> {
    if needle.len() > haystack.len() {
        return None;
    }
    let mut chars = haystack.chars().enumerate();
    let mut word_start = true;
    let mut greedy = Alignment::default();
    for wanted in needle.chars() {
        loop {
            let (pos, ch) = chars.next()?;
            let at_boundary = word_start;
            word_start = word_separator(ch);
            if ch == wanted {
                greedy.matched(pos, at_boundary);
                break;
            }
        }
    }
    let mut best = greedy.score;
    if let Some(start) = haystack.find(needle) {
        let mut contiguous = Alignment::default();
        let mut boundary = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(word_separator);
        for (pos, ch) in needle.chars().enumerate() {
            contiguous.matched(pos, boundary);
            boundary = word_separator(ch);
        }
        best = best.max(contiguous.score + 40);
    }
    if haystack == needle {
        best += 400;
    } else if haystack.starts_with(needle) {
        best += 180;
    }
    Some(best)
}

pub(crate) fn normalized_score(
    query: &str,
    path: &str,
    name: &str,
    kind: MentionCandidateKind,
    depth: i32,
) -> Option<i32> {
    let directory = kind == MentionCandidateKind::Directory;
    if query.is_empty() {
        return Some(100 + if directory { 20 } else { 0 } - depth * 12 - path.len() as i32);
    }
    let path_score = subsequence_score_single(query, path)?;
    let name_score = if name == path {
        Some(path_score)
    } else {
        subsequence_score_single(query, name)
    };
    Some(
        path_score + name_score.map_or(0, |s| s + 220) + if directory { 15 } else { 0 }
            - depth * 6
            - path.len() as i32,
    )
}

pub fn fuzzy_subsequence_score(
    query: &str,
    candidate_path: &str,
    candidate_name: &str,
    kind: MentionCandidateKind,
) -> Option<i32> {
    normalized_score(
        &query.trim().to_ascii_lowercase(),
        &candidate_path.to_ascii_lowercase(),
        &candidate_name.to_ascii_lowercase(),
        kind,
        candidate_path.trim_end_matches('/').matches('/').count() as i32,
    )
}

pub fn format_mention_replacement(
    candidate: &MentionCandidate,
    preserve_suffix: &str,
    force_quote: bool,
) -> (String, usize) {
    let needs_quotes = force_quote || candidate.path.chars().any(char::is_whitespace);
    let is_dir = candidate.kind == MentionCandidateKind::Directory;
    let body = if needs_quotes {
        format!("@\"{}\"", candidate.path)
    } else {
        format!("@{}", candidate.path)
    };

    if is_dir {
        let replacement = format!("{body}{preserve_suffix}");
        let cursor_offset = if needs_quotes {
            body.len().saturating_sub(1)
        } else {
            body.len()
        };
        (replacement, cursor_offset)
    } else {
        let replacement = format!("{body}{preserve_suffix} ");
        let cursor_offset = replacement.len();
        (replacement, cursor_offset)
    }
}
