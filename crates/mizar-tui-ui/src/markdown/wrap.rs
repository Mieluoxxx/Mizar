use std::sync::Arc;

use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::hyperlink::LineLink;

use super::inline::is_cjk_char;
use super::math::InlineFormula;
use super::{CopySource, LinkMeta, RenderedLine, RichSpan};

// Mirror Buffer::set_stringn so wrap points and image/link columns agree
// with the terminal cells occupied by joined emoji and combining marks.
fn grapheme_width(symbol: &str) -> usize {
    if symbol.contains(char::is_control) {
        0
    } else {
        usize::from(symbol.cell_width())
    }
}

fn display_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

pub fn wrap_styled_spans_rich(
    spans: Vec<Span<'static>>,
    prefix_first: Option<Span<'static>>,
    prefix_cont: Option<Span<'static>>,
    max_width: usize,
) -> Vec<RenderedLine> {
    wrap_styled_spans_with_prefixes(
        spans,
        prefix_first.as_slice(),
        prefix_cont.as_slice(),
        max_width,
    )
}

fn is_kinsoku_no_line_start(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
            | '」'
            | '』'
            | '”'
            | '’'
            | '…'
            | '—'
            | '–'
            | '～'
            | '·'
            | '・'
            | '％'
            | '°'
            | '.'
            | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
    )
}

fn is_kinsoku_no_line_end(ch: char) -> bool {
    matches!(
        ch,
        '（' | '【' | '《' | '「' | '『' | '“' | '‘' | '(' | '[' | '{'
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Space,
    Open,
    Close,
    Atom,
}

struct WrapItem {
    pieces: std::ops::Range<usize>,
    width: usize,
    kind: TokenKind,
}

type Piece<'a> = (&'a str, &'a RichSpan);

fn wrap_items<'a>(spans: &'a [RichSpan], avail_w: usize) -> (Vec<Piece<'a>>, Vec<WrapItem>) {
    let mut pieces = Vec::new();
    let mut items: Vec<WrapItem> = Vec::new();
    let mut emit = |kind, range: std::ops::Range<usize>, width| {
        if let Some(prev) = items.last_mut() {
            if (prev.kind == TokenKind::Open && kind != TokenKind::Space)
                || (kind == TokenKind::Close
                    && prev.kind != TokenKind::Space
                    && prev.width + width <= avail_w)
            {
                prev.pieces.end = range.end;
                prev.width += width;
                if kind != TokenKind::Open {
                    prev.kind = TokenKind::Atom;
                }
                return;
            }
            if prev.kind == TokenKind::Open {
                prev.kind = TokenKind::Atom;
            }
        }
        items.push(WrapItem {
            pieces: range,
            width,
            kind,
        });
    };
    let mut seen_non_space = false;
    let mut i = 0;
    while i < spans.len() {
        let rs = &spans[i];
        let text = rs.span.content.as_ref();
        let start_piece = pieces.len();
        if text == "\u{e0b6}"
            && let Some(end) =
                (i + 1..spans.len().min(i + 5)).find(|&j| spans[j].span.content == "\u{e0b4}")
        {
            let mut width = 0;
            for sp in &spans[i..=end] {
                pieces.push((sp.span.content.as_ref(), sp));
                width += display_width(&sp.span.content);
            }
            emit(TokenKind::Atom, start_piece..pieces.len(), width);
            seen_non_space = true;
            i = end + 1;
            continue;
        }
        i += 1;
        // Keep a formula together with its scripts, even when it has spaces.
        let formula = rs.math.is_some();
        if formula
            || (rs.span.style.bg.is_some_and(|c| c != Color::Reset)
                && !text.starts_with(' ')
                && !text.contains('\t'))
        {
            let width = display_width(text);
            let limit = if formula { avail_w } else { avail_w.min(28) };
            if (1..=limit).contains(&width) {
                pieces.push((text, rs));
                emit(TokenKind::Atom, start_piece..pieces.len(), width);
                seen_non_space = true;
                continue;
            }
        }
        let mut symbols = text.grapheme_indices(true).peekable();
        while let Some((start, symbol)) = symbols.next() {
            let ch = symbol.chars().next().unwrap();
            let mut width = grapheme_width(symbol);
            let kind = if symbol == " " {
                while symbols.next_if(|&(_, s)| s == " ").is_some() {
                    width += 1;
                }
                if seen_non_space {
                    TokenKind::Space
                } else {
                    TokenKind::Atom
                }
            } else {
                seen_non_space = true;
                if is_kinsoku_no_line_end(ch) {
                    TokenKind::Open
                } else if is_kinsoku_no_line_start(ch) {
                    TokenKind::Close
                } else {
                    if !is_cjk_char(ch) && width < 2 {
                        while let Some((_, s)) = symbols.next_if(|&(_, s)| s != " " && s.is_ascii())
                        {
                            width += grapheme_width(s);
                        }
                    }
                    TokenKind::Atom
                }
            };
            let end = symbols.peek().map_or(text.len(), |&(n, _)| n);
            let slot = pieces.len();
            pieces.push((&text[start..end], rs));
            emit(kind, slot..slot + 1, width);
        }
    }
    (pieces, items)
}

fn push_styled_piece(cur_spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = cur_spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
    } else {
        let mut content = String::with_capacity(text.len().max(64));
        content.push_str(text);
        cur_spans.push(Span::styled(content, style));
    }
}

pub(super) fn append_line_link(
    cur_links: &mut Vec<LineLink>,
    col_start: usize,
    col_end: usize,
    link: &LinkMeta,
) {
    if col_end <= col_start {
        return;
    }
    let start = col_start.min(u16::MAX as usize) as u16;
    let end = col_end.min(u16::MAX as usize) as u16;
    if end <= start {
        return;
    }
    if let Some(last) = cur_links.last_mut()
        && last.group_id == link.group_id
        && last.col_end == start
    {
        last.col_end = end;
        return;
    }
    cur_links.push(LineLink {
        col_start: start,
        col_end: end,
        url: Arc::clone(&link.url),
        group_id: link.group_id,
    });
}

fn push_pieces_with_width(
    cur_spans: &mut Vec<Span<'static>>,
    cur_links: &mut Vec<LineLink>,
    formulas: &mut Vec<InlineFormula>,
    cur_col: &mut usize,
    pieces: &[Piece<'_>],
    known_width: usize,
) {
    if pieces
        .iter()
        .all(|(_, rs)| rs.link.is_none() && rs.math.is_none())
    {
        for &(t, rs) in pieces {
            push_styled_piece(cur_spans, t, rs.span.style);
        }
        *cur_col += known_width;
        return;
    }
    for &(t, rs) in pieces {
        if t.is_empty() {
            continue;
        }
        let pw = display_width(t);
        let start_col = *cur_col;
        push_styled_piece(cur_spans, t, rs.span.style);
        *cur_col += pw;
        if let Some(lm) = &rs.link {
            append_line_link(cur_links, start_col, *cur_col, lm);
        }
        if let Some(source) = &rs.math
            && t == rs.span.content
            && *cur_col <= u16::MAX as usize
        {
            formulas.push(InlineFormula {
                col: start_col as u16,
                width: pw as u16,
                source: source.clone(),
            });
        }
    }
}

fn is_preferred_atom_break(ch: char) -> bool {
    matches!(
        ch,
        '/' | '\\' | '-' | '_' | '.' | ',' | ';' | ':' | ' ' | '(' | '&' | '?' | '='
    )
}

fn split_pieces_at_separators<'a>(pieces: &[Piece<'a>]) -> Vec<(Vec<Piece<'a>>, usize)> {
    let mut chunks = Vec::new();
    let mut part = Vec::new();
    let mut width = 0;
    for &(text, rs) in pieces {
        let mut start = 0;
        let mut symbols = text.grapheme_indices(true).peekable();
        while let Some((i, symbol)) = symbols.next() {
            width += grapheme_width(symbol);
            if is_preferred_atom_break(symbol.chars().next().unwrap())
                && !(matches!(symbol, ":" | ".")
                    && symbols.peek().is_some_and(|&(_, s)| s == symbol))
            {
                let end = i + symbol.len();
                part.push((&text[start..end], rs));
                chunks.push((std::mem::take(&mut part), std::mem::take(&mut width)));
                start = end;
            }
        }
        if start < text.len() {
            part.push((&text[start..], rs));
        }
    }
    if !part.is_empty() {
        chunks.push((part, width));
    }
    chunks
}

pub(super) fn wrap_styled_spans_with_prefixes(
    spans: Vec<Span<'static>>,
    prefix_first: &[Span<'static>],
    prefix_cont: &[Span<'static>],
    max_width: usize,
) -> Vec<RenderedLine> {
    wrap_rich_spans_with_prefixes(
        spans.into_iter().map(RichSpan::plain).collect(),
        prefix_first,
        prefix_cont,
        max_width,
    )
}

struct WrapLineBuilder<'a> {
    lines: Vec<RenderedLine>,
    cur_spans: Vec<Span<'static>>,
    cur_links: Vec<LineLink>,
    formulas: Vec<InlineFormula>,
    cur_col: usize,
    is_first: bool,
    copy: CopySource,
    has_content: bool,
    pending_space: Vec<Piece<'a>>,
    pending_space_w: usize,
    prefix_cont: &'a [Span<'static>],
}

impl<'a> WrapLineBuilder<'a> {
    fn new(prefix_first: &[Span<'static>], prefix_cont: &'a [Span<'static>]) -> Self {
        let mut this = Self {
            lines: Vec::new(),
            cur_spans: Vec::new(),
            cur_links: Vec::new(),
            formulas: Vec::new(),
            cur_col: 0,
            is_first: true,
            copy: CopySource::Rendered,
            has_content: false,
            pending_space: Vec::new(),
            pending_space_w: 0,
            prefix_cont,
        };
        this.push_prefixes(prefix_first);
        this
    }

    fn push_prefixes(&mut self, prefs: &[Span<'static>]) {
        for p in prefs {
            self.cur_col += display_width(&p.content);
            self.cur_spans.push(p.clone());
        }
    }

    fn flush(&mut self) {
        self.lines.push(RenderedLine {
            diagram: None,
            copy: std::mem::take(&mut self.copy),
            line: Line::from(std::mem::take(&mut self.cur_spans)),
            soft_wrapped: !self.is_first,
            links: std::mem::take(&mut self.cur_links),
            formulas: std::mem::take(&mut self.formulas),
        });
        // Only TokenKind::Space is deferred, so its width is the exact
        // number of source spaces hidden between the two display rows.
        if self.pending_space_w > 0 {
            self.copy = CopySource::AfterSpaces(self.pending_space_w);
            self.clear_space();
        }
        self.is_first = false;
        self.cur_col = 0;
        self.has_content = false;
        self.push_prefixes(self.prefix_cont);
    }

    fn clear_space(&mut self) {
        self.pending_space.clear();
        self.pending_space_w = 0;
    }

    fn flush_space(&mut self) {
        if !self.pending_space.is_empty() {
            let sw = std::mem::take(&mut self.pending_space_w);
            push_pieces_with_width(
                &mut self.cur_spans,
                &mut self.cur_links,
                &mut self.formulas,
                &mut self.cur_col,
                &self.pending_space,
                sw,
            );
            self.pending_space.clear();
        }
    }

    fn push_pieces(&mut self, pieces: &[Piece<'_>], known_width: usize) {
        push_pieces_with_width(
            &mut self.cur_spans,
            &mut self.cur_links,
            &mut self.formulas,
            &mut self.cur_col,
            pieces,
            known_width,
        );
        self.has_content = true;
    }

    fn finish(mut self, width: usize) -> Vec<RenderedLine> {
        if self.cur_col + self.pending_space_w <= width {
            self.flush_space();
        }
        self.lines.push(RenderedLine {
            diagram: None,
            copy: self.copy,
            line: Line::from(self.cur_spans),
            soft_wrapped: !self.is_first,
            links: self.cur_links,
            formulas: self.formulas,
        });
        self.lines
    }
}

pub(super) fn wrap_rich_spans_with_prefixes(
    spans: Vec<RichSpan>,
    prefix_first: &[Span<'static>],
    prefix_cont: &[Span<'static>],
    max_width: usize,
) -> Vec<RenderedLine> {
    let width = max_width.max(2);
    let cont_prefix_w: usize = prefix_cont.iter().map(|p| display_width(&p.content)).sum();
    let avail_w = width.saturating_sub(cont_prefix_w).max(1);

    let (source, items) = wrap_items(&spans, avail_w);
    let mut b = WrapLineBuilder::new(prefix_first, prefix_cont);

    for item in items {
        let pieces = &source[item.pieces];
        if item.kind == TokenKind::Space {
            b.pending_space.extend_from_slice(pieces);
            b.pending_space_w += item.width;
            continue;
        }
        let aw = item.width;
        if b.cur_col + b.pending_space_w + aw <= width {
            b.flush_space();
            b.push_pieces(pieces, aw);
        } else if aw <= avail_w && (b.has_content || b.cur_col > 0) {
            b.flush();
            b.push_pieces(pieces, aw);
        } else {
            if b.has_content {
                b.flush();
            } else if b.cur_col + b.pending_space_w <= width {
                b.flush_space();
            } else {
                b.clear_space();
            }

            for (sub_pieces, sub_w) in split_pieces_at_separators(pieces) {
                if sub_w <= avail_w && b.cur_col + sub_w <= width {
                    b.push_pieces(&sub_pieces, sub_w);
                    continue;
                }
                if sub_w <= avail_w && b.has_content {
                    b.flush();
                    b.push_pieces(&sub_pieces, sub_w);
                    continue;
                }
                for (t, rs) in sub_pieces {
                    let st = rs.span.style;
                    let link = rs.link.as_ref();
                    let mut start = 0;
                    let mut chunk_start_col = b.cur_col;
                    for (i, symbol) in t.grapheme_indices(true) {
                        let cw = grapheme_width(symbol);
                        if cw > 0 && b.cur_col + cw > width && b.cur_col > 0 {
                            if start < i {
                                push_styled_piece(&mut b.cur_spans, &t[start..i], st);
                                if let Some(lm) = link {
                                    append_line_link(
                                        &mut b.cur_links,
                                        chunk_start_col,
                                        b.cur_col,
                                        lm,
                                    );
                                }
                            }
                            start = i;
                            b.flush();
                            chunk_start_col = b.cur_col;
                        }
                        b.cur_col += cw;
                        b.has_content = true;
                    }
                    if start < t.len() {
                        push_styled_piece(&mut b.cur_spans, &t[start..], st);
                        if let Some(lm) = link {
                            append_line_link(&mut b.cur_links, chunk_start_col, b.cur_col, lm);
                        }
                    }
                }
            }
        }
    }

    b.finish(width)
}
