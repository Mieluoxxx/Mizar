//! 轻量代码行词法高亮（字符串、注释、数字、类型名与关键字）。

use ratatui::style::Style;
use ratatui::text::Span;

use crate::theme::Theme;

/// 轻量关键词/字符串/注释着色（覆盖 Rust/TS/JS/Python/Shell/JSON 常见语法）。
pub(super) fn highlight_code_line(line: &str, lang: &str, theme: &Theme) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//")
        || (trimmed.starts_with('#')
            && matches!(
                lang.to_ascii_lowercase().as_str(),
                "py" | "python" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | ""
            ))
    {
        return vec![Span::styled(
            line.to_string(),
            Style::default().fg(theme.syntax_comment),
        )];
    }

    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    let base_style = Style::default().fg(theme.code_fg);

    while i < bytes.len() {
        let b = bytes[i];
        // 行尾注释
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            if i > plain_start {
                spans.push(Span::styled(line[plain_start..i].to_string(), base_style));
            }
            spans.push(Span::styled(
                line[i..].to_string(),
                Style::default().fg(theme.syntax_comment),
            ));
            return spans;
        }
        // 字符串字面量
        if b == b'"' || b == b'\'' {
            if i > plain_start {
                spans.push(Span::styled(line[plain_start..i].to_string(), base_style));
            }
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(Span::styled(
                line[start..i].to_string(),
                Style::default().fg(theme.syntax_string),
            ));
            plain_start = i;
            continue;
        }
        // 标识符 / 关键词 / 数字
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let token = &line[start..i];
            let token_color = if token.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
                Some(theme.syntax_number)
            } else if is_code_keyword(token) {
                Some(theme.syntax_keyword)
            } else if token.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                Some(theme.syntax_type)
            } else {
                None
            };
            if let Some(color) = token_color {
                if start > plain_start {
                    spans.push(Span::styled(
                        line[plain_start..start].to_string(),
                        base_style,
                    ));
                }
                spans.push(Span::styled(token.to_string(), Style::default().fg(color)));
                plain_start = i;
            }
            continue;
        }
        // UTF-8 多字节字符安全步进
        let ch_len = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        i += ch_len;
    }

    if plain_start < line.len() {
        spans.push(Span::styled(line[plain_start..].to_string(), base_style));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base_style));
    }
    spans
}

fn is_code_keyword(token: &str) -> bool {
    matches!(
        token,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "match"
            | "if"
            | "else"
            | "return"
            | "async"
            | "await"
            | "use"
            | "mod"
            | "crate"
            | "self"
            | "Self"
            | "const"
            | "type"
            | "where"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "function"
            | "import"
            | "export"
            | "from"
            | "def"
            | "class"
    )
}
