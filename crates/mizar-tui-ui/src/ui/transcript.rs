use mizar_client_core::ui_format;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chrome::render_inline_pills;
use super::reading_column;
use super::tool_card::{build_tool_lines, compute_tool_group_ctx};
use super::welcome::render_corner_badge;
use crate::app::{
    AppState, AssistantRows, ChatItem, ItemRenderKey, NoticeLevel, TextAnchor, truncate_display,
};
use crate::emphasis::EmphasisConfig;
use crate::markdown::{
    CopySource, MarkdownView, RenderedLine, extend_rendered_lines_reindexed,
    extend_rendered_lines_with_base, render_inline_line_rich, render_with_view,
    wrap_spans_with_bare_links, wrap_styled_spans_rich,
};
use crate::reveal::RevealSlot;
use crate::selection::{ChatAnchors, LogicalPoint, LogicalRow, SelectionPane, extract_line_slice};
use crate::theme::Theme;
use crate::timeline_rail::{
    RAIL_MIN_TERMINAL_WIDTH, RAIL_MIN_TURNS, RAIL_WIDTH, build_timeline_snapshot,
    compute_rail_geometry, render_timeline_rail,
};

const SPEAKER_GUTTER_WIDTH: u16 = 8;
const USER_RAIL: &str = "┃ ";

fn prepare_item(
    app: &mut AppState,
    idx: usize,
    width: usize,
    has_gutter: bool,
) -> Option<Arc<[RenderedLine]>> {
    let theme = &app.theme;
    let streaming = idx + 1 == app.items.len() && app.is_busy();
    let item = &app.items[idx];
    let meta = &app.item_meta[idx];
    let cache = &mut app.item_cache;
    let mut key = ItemRenderKey {
        revision: meta.revision,
        has_reasoning: false,
        reasoning_len: 0,
        text_len: 0,
        folded_lines: 0,
    };
    let lines = match item {
        ChatItem::Assistant { reasoning, text } => {
            let view = MarkdownView {
                thinking: false,
                offset: 0,
                graphics: app.image_previews.supports_math(),
                mode: app.interaction_mode,
                show_source: &meta.diagram_sources,
            };
            if !streaming {
                cache.finish_stream(meta.generation);
            }
            let has_reasoning = !reasoning.trim().is_empty();
            let vis_reason = if app.show_thinking && has_reasoning {
                app.metrics
                    .reveal
                    .visible_slice(RevealSlot::AssistantReasoning(idx), reasoning)
            } else {
                ""
            };
            let vis_text = app
                .metrics
                .reveal
                .visible_slice(RevealSlot::AssistantText(idx), text);
            let folded = if !app.show_thinking && has_reasoning {
                meta.reasoning_newlines + usize::from(!reasoning.ends_with('\n'))
            } else {
                0
            };
            key.reasoning_len = vis_reason.len();
            key.text_len = vis_text.len();
            key.folded_lines = folded;
            key.has_reasoning = has_reasoning;
            if streaming {
                let ready = cache
                    .stream
                    .as_ref()
                    .is_some_and(|s| s.generation == meta.generation);
                if ready && cache.get_height(idx, &key).is_some() {
                    return None;
                }
                if !ready {
                    cache.stream = Some(AssistantRows {
                        generation: meta.generation,
                        ..Default::default()
                    });
                }
                let stream = cache.stream.as_mut().unwrap();
                stream.reasoning.update(
                    vis_reason,
                    width.saturating_sub(2),
                    theme,
                    &app.emphasis,
                    MarkdownView {
                        thinking: true,
                        ..view
                    },
                );
                stream
                    .body
                    .update(vis_text, width, theme, &app.emphasis, view);
                let heading = (folded, !has_reasoning && vis_text.is_empty());
                if stream.heading != Some(heading) {
                    stream.leading = if folded > 0 {
                        collapsed_reasoning(folded, width, theme)
                    } else if heading.1 {
                        vec![waiting_line(theme)]
                    } else {
                        Vec::new()
                    };
                    stream.heading = Some(heading);
                }
                let height = stream.len();
                cache.record_height_only(idx, key, height);
                return None;
            }
            if let Some(lines) = cache.get_lines(idx, &key) {
                return Some(lines);
            }
            if !has_reasoning && text.is_empty() {
                Vec::new()
            } else {
                build_assistant_lines(
                    &key,
                    vis_reason,
                    vis_text,
                    view,
                    width,
                    theme,
                    &app.emphasis,
                )
            }
        }
        _ => {
            if let Some(lines) = cache.get_lines(idx, &key) {
                return Some(lines);
            }
            match item {
                ChatItem::User { text } => build_user_lines(text, width, has_gutter, theme),
                ChatItem::ToolCall {
                    id,
                    name,
                    args_summary,
                    status,
                    output_preview,
                } => build_tool_lines(
                    name,
                    args_summary,
                    *status,
                    output_preview,
                    app.tool_extras.get(id),
                    app.verbose_expanded,
                    compute_tool_group_ctx(&app.items, idx),
                    width,
                    theme,
                ),
                ChatItem::Notice { level, text } => {
                    build_notice_lines(*level, text, width, theme, &app.emphasis)
                }
                ChatItem::Assistant { .. } => unreachable!(),
            }
        }
    };
    let rows: Arc<[RenderedLine]> = lines.into();
    cache.insert_lines(idx, key, Arc::clone(&rows));
    Some(rows)
}

fn measure_row(app: &mut AppState, idx: usize, width: usize, has_gutter: bool) -> usize {
    if let Some(height) = app.item_cache.measured_height(idx)
        && !(idx + 1 == app.items.len() && matches!(app.items[idx], ChatItem::Assistant { .. }))
    {
        return height;
    }
    prepare_item(app, idx, width, has_gutter);
    app.item_cache.measured_height(idx).unwrap_or_default()
}

fn sync_item_cache_layout(app: &mut AppState, width_usize: usize, has_gutter: bool) {
    let total_items = app.items.len();
    app.item_cache.configure(
        width_usize,
        app.emphasis,
        app.show_thinking,
        app.verbose_expanded,
        has_gutter,
    );
    for idx in app.item_cache.measured_end()..total_items {
        let estimated = match &app.items[idx] {
            ChatItem::User { text } | ChatItem::Notice { text, .. } => 2 + text.len() / width_usize,
            ChatItem::Assistant { text, reasoning } => {
                let bytes = text.len()
                    + if app.show_thinking {
                        reasoning.len()
                    } else {
                        0
                    };
                2 + bytes / width_usize
            }
            ChatItem::ToolCall { .. } => {
                if app.verbose_expanded {
                    6
                } else {
                    2
                }
            }
        };
        app.item_cache.append_estimate(estimated);
    }
}

pub(crate) fn extract_chat_selection(
    app: &mut AppState,
    start: LogicalPoint,
    end: LogicalPoint,
) -> Option<String> {
    let content_area = app.frame.selection_geom.chat_rect?;
    let has_gutter = app.frame.selection_geom.chat_has_gutter;
    let width = content_area.width;
    if width == 0 {
        return None;
    }
    let width_usize = usize::from(width);
    let max_col = width.saturating_sub(1);
    sync_item_cache_layout(app, width_usize, has_gutter);

    let mut scratch = Buffer::empty(Rect::new(0, 0, width, 1));
    let mut out = " ".repeat(app.selection.chat_anchors.map_or(0, |a| a.leading_spaces));
    let single_cell = app.selection.chat_anchors.and_then(|a| a.single_cell);
    let mut first_emitted = true;

    let mut emit_row = |lrow: LogicalRow, rl: &RenderedLine, item: Option<&ChatItem>| {
        let col_lo = if lrow == start.row {
            start.col.min(max_col)
        } else {
            0
        };
        let col_hi = if lrow == end.row {
            end.col.min(max_col)
        } else {
            max_col
        };
        if col_hi < col_lo {
            return;
        }
        let cell = rl.copy.table_cell(single_cell);
        let clean = match &rl.copy {
            CopySource::Decoration => return,
            CopySource::Code { range, thinking } => {
                let Some(ChatItem::Assistant { text, reasoning }) = item else {
                    return;
                };
                let source = if *thinking { reasoning } else { text };
                let Some(row) = source.get(range.clone()) else {
                    return;
                };
                crate::markdown::selected_code(row, col_lo, col_hi)
            }
            CopySource::Rendered
            | CopySource::Table { .. }
            | CopySource::TableOuterBorder
            | CopySource::Wrapped { .. } => {
                let col_lo = col_lo.max(rl.copy_start(matches!(item, Some(ChatItem::User { .. }))));
                let (lo, hi) = cell.map_or((col_lo, col_hi), |c| {
                    (
                        col_lo.max(c.start),
                        col_hi.min(c.start.saturating_add(c.width - 1)),
                    )
                });
                extract_line_slice(&mut scratch, &rl.line, width, lo, hi)
            }
        };
        if first_emitted && clean.is_empty() && lrow == start.row && col_lo > 0 {
            return;
        }
        if !first_emitted && let Some(cell) = cell {
            out.extend(std::iter::repeat_n(' ', cell.gap));
        } else if !first_emitted && !rl.soft_wrapped {
            out.push('\n');
        } else if !first_emitted
            && !clean.is_empty()
            && let CopySource::Wrapped { gap: count, .. } = rl.copy
        {
            out.extend(std::iter::repeat_n(' ', count));
        }
        out.push_str(&clean);
        first_emitted = false;
    };

    let (item_lo, item_lo_line) = match start.row {
        LogicalRow::ChatItem { item, line } => (item, line),
        LogicalRow::SidePanel(_) | LogicalRow::Screen(_) => return None,
    };
    let (item_hi_raw, item_hi_line) = match end.row {
        LogicalRow::ChatItem { item, line } => (item, line),
        LogicalRow::SidePanel(_) | LogicalRow::Screen(_) => return None,
    };
    if !app.items.is_empty() && item_lo < app.items.len() {
        let item_hi = item_hi_raw.min(app.items.len() - 1);
        for idx in item_lo..=item_hi {
            let rows = prepare_item(app, idx, width_usize, has_gutter);
            let stream = app.item_cache.stream.as_ref();
            let count = rows
                .as_ref()
                .map_or_else(|| stream.map_or(0, |s| s.len()), |r| r.len());
            if count == 0 {
                continue;
            }
            let line_lo = if idx == item_lo { item_lo_line } else { 0 };
            let line_hi = if idx == item_hi_raw {
                item_hi_line.min(count - 1)
            } else {
                count - 1
            };
            if line_lo > line_hi {
                continue;
            }
            for i in line_lo..=line_hi {
                let rl = rows
                    .as_ref()
                    .map_or_else(|| stream.unwrap().row_with_part(i).0, |r| &r[i]);
                emit_row(
                    LogicalRow::ChatItem { item: idx, line: i },
                    rl,
                    Some(&app.items[idx]),
                );
            }
        }
    }

    (!out.trim().is_empty()).then_some(out)
}

fn capture_anchor(app: &mut AppState, point: LogicalPoint) -> Option<TextAnchor> {
    let LogicalRow::ChatItem { item, .. } = point.row else {
        return None;
    };
    let generation = app.item_meta.get(item)?.generation;
    let user = matches!(app.items.get(item)?, ChatItem::User { .. });
    let capture = |app: &AppState| app.item_cache.capture(point, generation, user);
    capture(app).or_else(|| {
        // Copying a long selection can evict its first row from the LRU.
        let (width, gutter) = app.item_cache.current_columns();
        if width == 0 {
            return None;
        }
        prepare_item(app, item, width, gutter);
        capture(app)
    })
}

fn resolve_anchor(
    app: &mut AppState,
    anchor: TextAnchor,
    inclusive_end: bool,
) -> Option<(LogicalPoint, usize)> {
    let generation = app.item_meta.get(anchor.item)?.generation;
    let (width, gutter) = app.item_cache.current_columns();
    prepare_item(app, anchor.item, width, gutter);
    app.item_cache.resolve(anchor, generation, inclusive_end)
}

fn reflow_transcript(app: &mut AppState, area: Rect, has_gutter: bool) -> Option<(usize, usize)> {
    let width = usize::from(area.width.max(1));
    let scroll = app.viewport.scroll_from_top;
    let busy = app.is_busy();
    let cache = &mut app.item_cache;
    let old = (!app.viewport.auto_scroll)
        .then(|| cache.anchor(scroll + cache.sticky_rows))
        .flatten();
    if app.viewport.auto_scroll || cache.reading.is_some_and(|(row, _)| row != scroll) {
        cache.reading = None;
    }
    let resized = cache.columns_changed(width, has_gutter);
    let affected = |item: usize, line: usize| {
        resized
            || cache.stream.as_ref().is_some_and(|stream| {
                app.item_meta
                    .get(item)
                    .is_some_and(|m| m.generation == stream.generation)
                    && (!busy || item + 1 != app.items.len() || line >= stream.stable_rows())
            })
    };
    let reading = old.filter(|&(item, line)| affected(item, line));
    let endpoints = if app.selection.pane == Some(SelectionPane::Chat)
        && let (Some(a), Some(b)) = (app.selection.anchor, app.selection.focus)
        && let (
            LogicalRow::ChatItem { item: i, line: ai },
            LogicalRow::ChatItem { item: j, line: bj },
        ) = (a.row, b.row)
        && (resized || (!app.selection.dragging && (affected(i, ai) || affected(j, bj))))
    {
        Some((a, b))
    } else {
        None
    };
    let point = reading.and_then(|(item, line)| {
        app.item_cache
            .reading
            .map(|(_, anchor)| anchor)
            .or_else(|| {
                capture_anchor(
                    app,
                    LogicalPoint {
                        row: LogicalRow::ChatItem { item, line },
                        col: 0,
                    },
                )
            })
    });
    let selection = endpoints.and_then(|(a, b)| {
        app.selection.chat_anchors.or_else(|| {
            let start = capture_anchor(app, a.min(b))?;
            let end = capture_anchor(app, a.max(b))?;
            Some(ChatAnchors {
                single_cell: start
                    .cell
                    .filter(|&c| a.row == b.row && end.cell == Some(c)),
                start,
                end,
                reversed: a > b,
                leading_spaces: 0,
            })
        })
    });
    sync_item_cache_layout(app, width, has_gutter);
    if endpoints.is_some() {
        if let Some(mut anchors) = selection
            && let Some((start, spaces)) = resolve_anchor(app, anchors.start, false)
            && let Some((end, _)) = resolve_anchor(app, anchors.end, true)
        {
            anchors.leading_spaces = spaces;
            app.selection.reflow_chat(area, anchors, start, end);
        } else {
            app.selection.clear();
        }
    }
    if let Some(anchor) = point
        && let Some((
            LogicalPoint {
                row: LogicalRow::ChatItem { item, line },
                ..
            },
            _,
        )) = resolve_anchor(app, anchor, false)
    {
        app.item_cache.reading = Some((scroll, anchor));
        return Some((item, line));
    }
    old
}

pub(super) fn render_transcript(frame: &mut Frame<'_>, area: Rect, app: &mut AppState) {
    let total_items = app.items.len();
    let user_turn_count = app.user_items.len();
    let reserve_rail = app.features.timeline_rail
        && area.width >= RAIL_MIN_TERMINAL_WIDTH
        && area.height >= 3
        && user_turn_count >= RAIL_MIN_TURNS;

    let main_w = if reserve_rail {
        area.width.saturating_sub(RAIL_WIDTH)
    } else {
        area.width
    };
    let main_area = Rect::new(area.x, area.y, main_w, area.height);

    // 顶部留一行透气并显示低调右上角徽标，与星空欢迎屏保持同位衔接。
    let top_inset = u16::from(main_area.height >= 5);
    if top_inset > 0 {
        render_corner_badge(frame, main_area, &app.theme);
    }

    let col = reading_column(main_area);
    let content_area = Rect::new(
        col.x,
        main_area.y.saturating_add(top_inset),
        col.width,
        main_area.height.saturating_sub(top_inset),
    );
    let has_gutter = content_area.x.saturating_sub(main_area.x) >= SPEAKER_GUTTER_WIDTH;
    app.frame.selection_geom.chat_rect = Some(content_area);
    app.frame.selection_geom.chat_has_gutter = has_gutter;

    let width_usize = content_area.width.max(1) as usize;
    let anchor = reflow_transcript(app, content_area, has_gutter);
    let view = usize::from(content_area.height);
    let mut budget = view + view.min(12);
    if app.viewport.auto_scroll {
        for idx in (0..total_items).rev() {
            budget = budget.saturating_sub(measure_row(app, idx, width_usize, has_gutter));
            if budget == 0 {
                break;
            }
        }
    } else {
        let anchor = anchor.filter(|&(i, _)| i < total_items);
        let (first, within) = anchor.unwrap_or_else(|| {
            let row = app.viewport.scroll_from_top;
            let idx = app.item_cache.item_at(row);
            (idx, row.saturating_sub(app.item_cache.top(idx)))
        });
        let mut local = within;
        for idx in first..total_items {
            let actual = measure_row(app, idx, width_usize, has_gutter);
            if idx == first {
                local = within.min(actual.saturating_sub(1));
            }
            budget = budget.saturating_sub(if idx == first { actual - local } else { actual });
            if budget == 0 {
                break;
            }
        }
        let mut above = budget.max(4);
        for idx in (0..first).rev() {
            above = above.saturating_sub(measure_row(app, idx, width_usize, has_gutter));
            if above == 0 {
                break;
            }
        }
        app.viewport.scroll_from_top =
            (app.item_cache.top(first) + local).saturating_sub(app.item_cache.sticky_rows);
    }
    let total_lines = app.item_cache.top(total_items);
    let scroll_top = if app.items.is_empty() && app.viewport.auto_scroll {
        app.viewport.last_viewport_height = content_area.height;
        app.viewport.last_total_lines = total_lines;
        app.viewport.scroll_from_top = 0;
        0
    } else {
        app.effective_scroll(content_area.height, total_lines)
    };
    let max_scroll = total_lines.saturating_sub(usize::from(content_area.height));
    if app.features.timeline_rail {
        let first_below = app.item_cache.item_at(scroll_top) + 1;
        app.frame.timeline_snap =
            build_timeline_snapshot(&app.user_items, scroll_top, max_scroll, first_below, |i| {
                app.item_cache.top(i)
            });
    }

    let show_sticky = content_area.height >= 6
        && app.frame.timeline_snap.pinned_idx.is_some()
        && total_lines > content_area.height as usize;

    let buf = frame.buffer_mut();
    let sticky_rows: usize = if show_sticky {
        if let Some(pinned_idx) = app.frame.timeline_snap.pinned_idx
            && let ChatItem::User { text } = &app.items[app.user_items[pinned_idx]]
        {
            let sticky_rect = Rect::new(content_area.x, content_area.y, content_area.width, 1);
            buf.set_style(sticky_rect, Style::default().bg(app.theme.panel_bg));
            let label = format!(
                "↳ Turn #{}: {}",
                pinned_idx + 1,
                truncate_display(
                    text.lines().find(|s| !s.trim().is_empty()).unwrap_or(text),
                    content_area.width.saturating_sub(14) as usize
                )
            );
            buf.set_stringn(
                content_area.x,
                content_area.y,
                label,
                content_area.width as usize,
                Style::default()
                    .fg(app.theme.text_muted)
                    .add_modifier(Modifier::BOLD),
            );
        }
        1
    } else {
        0
    };
    app.item_cache.sticky_rows = sticky_rows;
    if let Some((expected, _)) = &mut app.item_cache.reading {
        *expected = scroll_top;
    }
    app.frame.selection_geom.chat_sticky_rows = sticky_rows as u16;

    let view_h = content_area.height as usize;
    let vis_line_start = scroll_top + sticky_rows;
    let vis_line_end = scroll_top + view_h;
    let mut row_off = sticky_rows;

    let show_math = app.image_previews.supports_math()
        && !app.overlay.is_open()
        && app.selection.normalized_bounds().is_none();
    let first_visible = app.item_cache.item_at(vis_line_start);
    let mut item_start = app.item_cache.top(first_visible);
    for idx in first_visible..total_items {
        if item_start >= vis_line_end || row_off >= view_h {
            break;
        }
        let base_scope = idx
            .saturating_mul(2)
            .saturating_add(1)
            .min(u32::MAX as usize - 1) as u32;
        let rows = prepare_item(app, idx, width_usize, has_gutter);
        let stream = app.item_cache.stream.as_ref();
        let count = rows
            .as_ref()
            .map_or_else(|| stream.unwrap().len(), |r| r.len());
        let local_start = vis_line_start.saturating_sub(item_start);
        let local_end = count.min(vis_line_end - item_start);
        let item_kind = match &app.items[idx] {
            ChatItem::User { .. } => SpeakerGutterKind::User,
            ChatItem::Assistant { .. } => SpeakerGutterKind::Assistant,
            _ => SpeakerGutterKind::None,
        };
        for i in local_start..local_end {
            let (rl, is_reasoning_part) = rows
                .as_ref()
                .map_or_else(|| stream.unwrap().row_with_part(i), |r| (&r[i], false));
            if let Some(header) = rl.diagram.as_deref() {
                let indent = if header.thinking { 2 } else { 0 };
                let rect = Rect::new(
                    content_area.x + indent,
                    content_area.y + row_off as u16,
                    content_area.width.saturating_sub(indent),
                    1,
                );
                app.frame.diagram_hits.push((rect, idx, header.clone()));
            }
            let scope_id = if is_reasoning_part {
                base_scope
            } else {
                base_scope.saturating_add(1)
            };
            let y = content_area.y + row_off as u16;
            if has_gutter {
                paint_speaker_gutter(buf, content_area.x, y, item_kind, i, count, &app.theme);
            }
            let (end, _) = buf.set_line(content_area.x, y, &rl.line, content_area.width);
            if show_math {
                for formula in &rl.formulas {
                    if formula.col.saturating_add(formula.width)
                        > end.saturating_sub(content_area.x)
                        || formula.width == 0
                    {
                        continue;
                    }
                    let rect = Rect::new(content_area.x + formula.col, y, formula.width, 1);
                    let ink = buf[(rect.x, rect.y)].fg;
                    if let Some(proto) = app.image_previews.inline_formula(formula, ink) {
                        ratatui::widgets::Clear.render(rect, buf);
                        buf.set_style(rect, Style::default().bg(app.theme.panel_bg));
                        ratatui_image::Image::new(proto).render(rect, buf);
                    }
                }
            }
            Arc::make_mut(&mut app.frame.link_map).push_line_links(
                y,
                content_area.x,
                content_area.width,
                scope_id,
                &rl.links,
            );
            let prefix = match rl.copy {
                CopySource::Wrapped { prefix, .. } if rl.soft_wrapped => prefix,
                _ => 0,
            };
            let logical_row = LogicalRow::ChatItem { item: idx, line: i };
            let (prefix, end) = if let Some(cell) = rl
                .copy
                .table_cell(app.selection.chat_anchors.and_then(|a| a.single_cell))
                && let Some((start, finish)) = app.selection.normalized_bounds()
                && (start.row..=finish.row).contains(&logical_row)
            {
                (
                    cell.start,
                    end.min(
                        content_area
                            .x
                            .saturating_add(cell.start)
                            .saturating_add(cell.width),
                    ),
                )
            } else {
                (prefix, end)
            };
            app.frame.selection_geom.push_row(
                SelectionPane::Chat,
                y,
                logical_row,
                content_area
                    .x
                    .saturating_add(prefix)
                    .min(end.saturating_sub(1).max(content_area.x)),
                end.max(content_area.x + 1),
                rl.soft_wrapped,
            );
            row_off += 1;
        }
        item_start += count;
    }

    render_formulas(frame, app, content_area, show_math);

    if reserve_rail {
        let rail_area = Rect::new(
            main_area.x + main_area.width,
            content_area.y,
            RAIL_WIDTH,
            content_area.height,
        );
        let at_bottom = app.viewport.auto_scroll || scroll_top >= max_scroll;
        if let Some(geo) = compute_rail_geometry(rail_area, &app.frame.timeline_snap, at_bottom) {
            app.frame
                .timeline_snap
                .save_targets(geo.window_start..geo.window_end, |turn| {
                    app.item_cache.top(app.user_items[turn])
                });
            render_timeline_rail(
                frame.buffer_mut(),
                &geo,
                &app.frame.timeline_snap,
                app.frame.hovered_rail_row,
                &app.theme,
            );
            app.frame.rail_geo = Some(geo);
        }
    }
}

#[derive(Clone, Copy)]
enum SpeakerGutterKind {
    None,
    User,
    Assistant,
}

fn paint_speaker_gutter(
    buf: &mut Buffer,
    col_x: u16,
    y: u16,
    kind: SpeakerGutterKind,
    line_idx: usize,
    total_lines: usize,
    theme: &Theme,
) {
    // 末行是项间空行，不画竖条。
    if line_idx + 1 >= total_lines {
        return;
    }
    let rail_x = col_x.saturating_sub(2);
    match kind {
        SpeakerGutterKind::User => {
            buf.set_string(rail_x, y, "┃", Style::default().fg(theme.accent));
            if line_idx == 0 {
                let label = "You";
                let lx = rail_x.saturating_sub(label.len() as u16 + 1);
                buf.set_string(lx, y, label, Style::default().fg(theme.text_muted));
            }
        }
        SpeakerGutterKind::Assistant => {
            if line_idx == 0 {
                buf.set_string(rail_x, y, "┃", Style::default().fg(theme.border));
                let label = "Mizar";
                let lx = rail_x.saturating_sub(label.len() as u16 + 1);
                buf.set_string(
                    lx,
                    y,
                    label,
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                );
            }
        }
        SpeakerGutterKind::None => {}
    }
}

fn render_formulas(frame: &mut Frame<'_>, app: &mut AppState, area: Rect, show_math: bool) {
    if !app.image_previews.supports_math() {
        return;
    }
    let ink = match app.theme.text {
        c @ Color::Rgb(..) => c,
        _ if app.theme.is_light => Color::Rgb(32, 32, 32),
        _ => Color::Rgb(230, 230, 230),
    };
    // Never paint a partial raster over the sticky heading, selection or popup.
    if show_math {
        for (rect, idx, header) in &app.frame.diagram_hits {
            let Some(height) = header.math_rows else {
                continue;
            };
            let body = Rect::new(rect.x, rect.bottom() + 1, rect.width, height);
            if height == 0 || header.copy.is_empty() || body.bottom() > area.bottom() {
                continue;
            }
            let ChatItem::Assistant { reasoning, text } = &app.items[*idx] else {
                continue;
            };
            let message = if header.thinking { reasoning } else { text };
            let Some(source) = message.get(header.source.clone()) else {
                continue;
            };
            let generation = app.item_meta[*idx].generation;
            if let Some(proto) =
                app.image_previews
                    .formula(generation, header, source, ink, body.as_size())
            {
                let size = proto.size();
                if size.width > body.width || size.height > body.height {
                    continue;
                }
                frame.render_widget(ratatui::widgets::Clear, body);
                frame
                    .buffer_mut()
                    .set_style(body, Style::default().bg(app.theme.panel_bg));
                let image = Rect::new(
                    body.x + (body.width - size.width) / 2,
                    body.y + (height - size.height) / 2,
                    size.width,
                    size.height,
                );
                frame.render_widget(ratatui_image::Image::new(proto), image);
            }
        }
    }
    app.image_previews.finish_formula_frame();
}

fn build_user_lines(
    text: &str,
    width: usize,
    has_gutter: bool,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    let user_style = Style::default().fg(theme.text).add_modifier(Modifier::BOLD);
    let image_pill_style = Style::default().fg(theme.info).add_modifier(Modifier::BOLD);
    let rail_span =
        (!has_gutter).then(|| Span::styled(USER_RAIL, Style::default().fg(theme.accent)));

    let mut max_link_group = 0u32;
    for line in text.split('\n') {
        let spans = render_inline_pills(line, user_style, image_pill_style, false);
        let wrapped =
            wrap_spans_with_bare_links(spans, rail_span.clone(), rail_span.clone(), width, theme);
        extend_rendered_lines_with_base(&mut out, wrapped, &mut max_link_group);
    }
    out.push(RenderedLine::hard(Line::raw("")));
    out
}

fn build_assistant_lines(
    key: &ItemRenderKey,
    vis_reasoning: &str,
    vis_text: &str,
    view: MarkdownView<'_>,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();

    if key.folded_lines > 0 {
        out.extend(collapsed_reasoning(key.folded_lines, width, theme));
    } else if !vis_reasoning.trim().is_empty() {
        let quote_w = width.saturating_sub(2).max(2);
        let r_lines = render_with_view(
            vis_reasoning,
            quote_w,
            theme,
            emphasis,
            MarkdownView {
                thinking: true,
                ..view
            },
        );
        for mut rl in r_lines {
            rl.style_reasoning(theme);
            out.push(rl);
        }
    }

    if !vis_text.is_empty() {
        if !out.is_empty() {
            out.push(RenderedLine::hard(Line::raw("")));
        }
        extend_rendered_lines_reindexed(
            &mut out,
            render_with_view(vis_text, width, theme, emphasis, view),
        );
    } else if !key.has_reasoning {
        out.push(waiting_line(theme));
    }

    out.push(RenderedLine::hard(Line::raw("")));
    out
}

fn waiting_line(theme: &Theme) -> RenderedLine {
    RenderedLine::hard(Line::from(Span::styled(
        "✦ …",
        Style::default().fg(theme.text_dim),
    )))
}

fn collapsed_reasoning(lines: usize, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    wrap_styled_spans_rich(
        vec![
            Span::styled("✦ ", Style::default().fg(theme.magenta)),
            Span::styled(
                ui_format!("思考 · {lines} 行", "thought · {lines} lines"),
                Style::default().fg(theme.text_muted),
            ),
            Span::styled(" ▸", Style::default().fg(theme.text_dim)),
        ],
        None,
        None,
        width,
    )
}

fn build_notice_lines(
    level: NoticeLevel,
    text: &str,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> Vec<RenderedLine> {
    let (prefix, color) = match level {
        NoticeLevel::Info if text.starts_with("✓ ") => ("", theme.success),
        NoticeLevel::Info if text.starts_with("✗ ") => ("", theme.error),
        NoticeLevel::Info if text.starts_with("◷ ") || text.starts_with("■ ") => {
            ("", theme.info)
        }
        NoticeLevel::Info => ("! ", theme.info),
        NoticeLevel::Warn => ("⚠ ", theme.warning),
        NoticeLevel::Error => ("✗ ", theme.error),
    };
    let mut out = Vec::new();
    let prefix_span = Span::styled(
        prefix,
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    );
    let cont_span = Span::raw("  ");
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut max_link_group = 0u32;
    for (idx, line) in raw_lines.iter().enumerate() {
        let pf = if idx == 0 {
            Some(prefix_span.clone())
        } else {
            Some(cont_span.clone())
        };
        let rendered = render_inline_line_rich(
            line,
            Style::default().fg(color),
            pf,
            Some(cont_span.clone()),
            width,
            theme,
            emphasis,
            false,
        );
        extend_rendered_lines_with_base(&mut out, rendered, &mut max_link_group);
    }
    out.push(RenderedLine::hard(Line::raw("")));
    out
}
