use mizar_client_core::ui_format;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chrome::render_inline_pills;
use super::tool_card::{build_tool_lines, compute_tool_group_ctx};
use super::welcome::cached_welcome_section;
use crate::app::{AppState, AssistantRows, ChatItem, ItemRenderKey, NoticeLevel, truncate_display};
use crate::emphasis::EmphasisConfig;
use crate::markdown::{
    CopySource, MarkdownView, RenderedLine, extend_rendered_lines_reindexed,
    extend_rendered_lines_with_base, render_inline_line_rich, render_with_view,
    wrap_spans_with_bare_links, wrap_styled_spans_rich,
};
use crate::reveal::RevealSlot;
use crate::selection::{LogicalPoint, LogicalRow, SelectionPane, extract_line_slice};
use crate::theme::Theme;
use crate::timeline_rail::{
    RAIL_MIN_TERMINAL_WIDTH, RAIL_MIN_TURNS, RAIL_WIDTH, build_timeline_snapshot,
    compute_rail_geometry, render_timeline_rail,
};

fn prepare_item(app: &mut AppState, idx: usize, width: usize) -> Option<Arc<[RenderedLine]>> {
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
            if !streaming
                && cache
                    .stream
                    .as_ref()
                    .is_some_and(|s| s.generation == meta.generation)
            {
                cache.stream = None;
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
                ChatItem::User { text } => build_user_lines(text, width, theme),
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

fn measure_row(app: &mut AppState, idx: usize, width: usize) -> usize {
    if let Some(height) = app.item_cache.measured_height(idx)
        && !(idx + 1 == app.items.len() && matches!(app.items[idx], ChatItem::Assistant { .. }))
    {
        return height;
    }
    prepare_item(app, idx, width);
    app.item_cache.measured_height(idx).unwrap_or_default()
}

fn sync_item_cache_layout(app: &mut AppState, width_usize: usize, welcome_total_lines: usize) {
    let total_items = app.items.len();
    app.item_cache.configure(
        width_usize,
        app.emphasis,
        app.show_thinking,
        app.verbose_expanded,
    );
    app.item_cache.welcome_rows = welcome_total_lines;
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
    let width = content_area.width;
    if width == 0 {
        return None;
    }
    let width_usize = usize::from(width);
    let max_col = width.saturating_sub(1);
    let welcome = cached_welcome_section(app, width_usize, usize::from(content_area.height));
    let welcome_total_lines = welcome.lines.len() + usize::from(!app.items.is_empty());
    sync_item_cache_layout(app, width_usize, welcome_total_lines);

    let mut scratch = Buffer::empty(Rect::new(0, 0, width, 1));
    let mut out = String::new();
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
            CopySource::Rendered => {
                extract_line_slice(&mut scratch, &rl.line, width, col_lo, col_hi)
            }
        };
        if first_emitted && clean.is_empty() && lrow == start.row && col_lo > 0 {
            return;
        }
        if !first_emitted && !rl.soft_wrapped {
            out.push('\n');
        }
        out.push_str(&clean);
        first_emitted = false;
    };

    if let LogicalRow::ChatWelcome(w0) = start.row
        && welcome_total_lines > 0
    {
        let w_end = match end.row {
            LogicalRow::ChatWelcome(w1) => w1.min(welcome_total_lines - 1),
            LogicalRow::ChatItem { .. } => welcome_total_lines - 1,
            LogicalRow::SidePanel(_) | LogicalRow::Screen(_) => return None,
        };
        let empty_rl = RenderedLine::hard(Line::raw(""));
        for line_idx in w0..=w_end {
            let rl = welcome.lines.get(line_idx).unwrap_or(&empty_rl);
            emit_row(LogicalRow::ChatWelcome(line_idx), rl, None);
        }
    }

    let (item_lo, item_lo_line) = match start.row {
        LogicalRow::ChatWelcome(_) => (0, 0),
        LogicalRow::ChatItem { item, line } => (item, line),
        LogicalRow::SidePanel(_) | LogicalRow::Screen(_) => return None,
    };
    let end_item_bound = match end.row {
        LogicalRow::ChatWelcome(_) => None,
        LogicalRow::ChatItem { item, line } => Some((item, line)),
        LogicalRow::SidePanel(_) | LogicalRow::Screen(_) => return None,
    };
    if let Some((item_hi_raw, item_hi_line)) = end_item_bound
        && !app.items.is_empty()
        && item_lo < app.items.len()
    {
        let item_hi = item_hi_raw.min(app.items.len() - 1);
        for idx in item_lo..=item_hi {
            let rows = prepare_item(app, idx, width_usize);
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

pub(super) fn render_transcript(frame: &mut Frame<'_>, area: Rect, app: &mut AppState) {
    let total_items = app.items.len();
    let user_turn_count = app.user_items.len();
    let reserve_rail = app.features.timeline_rail
        && area.width >= RAIL_MIN_TERMINAL_WIDTH
        && area.height >= 3
        && user_turn_count >= RAIL_MIN_TURNS;

    let content_w = if reserve_rail {
        area.width.saturating_sub(RAIL_WIDTH)
    } else {
        area.width
    };
    let content_area = Rect::new(area.x, area.y, content_w, area.height);
    app.frame.selection_geom.chat_rect = Some(content_area);

    let width_usize = content_area.width.max(1) as usize;

    let welcome = cached_welcome_section(app, width_usize, usize::from(content_area.height));
    let welcome_total_lines = welcome.lines.len() + usize::from(total_items > 0);
    let anchor = (!app.viewport.auto_scroll)
        .then(|| app.item_cache.anchor(app.viewport.scroll_from_top))
        .flatten();
    sync_item_cache_layout(app, width_usize, welcome_total_lines);
    let view = usize::from(content_area.height);
    let mut budget = view + view.min(12);
    if app.viewport.auto_scroll {
        for idx in (0..total_items).rev() {
            budget = budget.saturating_sub(measure_row(app, idx, width_usize));
            if budget == 0 {
                break;
            }
        }
    } else {
        let anchor = anchor.filter(|&(i, _)| i < total_items);
        let (first, within) = anchor.unwrap_or_else(|| {
            let row = app
                .viewport
                .scroll_from_top
                .saturating_sub(welcome_total_lines);
            let idx = app.item_cache.item_at(row);
            (idx, row.saturating_sub(app.item_cache.top(idx)))
        });
        let mut local = within;
        for idx in first..total_items {
            let actual = measure_row(app, idx, width_usize);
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
            above = above.saturating_sub(measure_row(app, idx, width_usize));
            if above == 0 {
                break;
            }
        }
        if anchor.is_some() || app.viewport.scroll_from_top >= welcome_total_lines {
            app.viewport.scroll_from_top = welcome_total_lines + app.item_cache.top(first) + local;
        }
    }
    let total_lines = welcome_total_lines + app.item_cache.top(total_items);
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
        let first_below = if scroll_top < welcome_total_lines {
            0
        } else {
            app.item_cache.item_at(scroll_top - welcome_total_lines) + 1
        };
        app.frame.timeline_snap = build_timeline_snapshot(
            &app.user_items,
            welcome_total_lines,
            scroll_top,
            max_scroll,
            first_below,
            |i| app.item_cache.top(i),
        );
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
            let sticky_bg = if app.theme.card_bg != Color::Reset {
                app.theme.card_bg
            } else {
                Color::DarkGray
            };
            buf.set_style(sticky_rect, Style::default().bg(sticky_bg));
            let label = format!(
                " ↳ Turn #{}: {} ",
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
                    .fg(app.theme.accent)
                    .bg(sticky_bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
        1
    } else {
        0
    };
    app.frame.selection_geom.chat_sticky_rows = sticky_rows as u16;

    let view_h = content_area.height as usize;
    let vis_line_start = scroll_top + sticky_rows;
    let vis_line_end = scroll_top + view_h;
    let mut row_off = sticky_rows;

    if vis_line_start < welcome_total_lines {
        let empty_rl = RenderedLine::hard(Line::raw(""));
        for line_idx in vis_line_start..welcome_total_lines.min(vis_line_end) {
            if row_off >= view_h {
                break;
            }
            let y = content_area.y + row_off as u16;
            let rl = welcome.lines.get(line_idx).unwrap_or(&empty_rl);
            let (end, _) = buf.set_line(content_area.x, y, &rl.line, content_area.width);
            Arc::make_mut(&mut app.frame.link_map).push_line_links(
                y,
                content_area.x,
                content_area.width,
                0,
                &rl.links,
            );
            app.frame.selection_geom.push_row(
                SelectionPane::Chat,
                y,
                LogicalRow::ChatWelcome(line_idx),
                content_area.x,
                end.max(content_area.x + 1),
                rl.soft_wrapped,
            );
            row_off += 1;
        }
    }

    let show_math = app.image_previews.supports_math()
        && !app.overlay.is_open()
        && app.selection.normalized_bounds().is_none();
    let first_visible = app
        .item_cache
        .item_at(vis_line_start.saturating_sub(welcome_total_lines));
    let mut item_start = welcome_total_lines + app.item_cache.top(first_visible);
    for idx in first_visible..total_items {
        if item_start >= vis_line_end || row_off >= view_h {
            break;
        }
        let base_scope = idx
            .saturating_mul(2)
            .saturating_add(1)
            .min(u32::MAX as usize - 1) as u32;
        let rows = prepare_item(app, idx, width_usize);
        let stream = app.item_cache.stream.as_ref();
        let count = rows
            .as_ref()
            .map_or_else(|| stream.unwrap().len(), |r| r.len());
        let local_start = vis_line_start.saturating_sub(item_start);
        let local_end = count.min(vis_line_end - item_start);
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
            app.frame.selection_geom.push_row(
                SelectionPane::Chat,
                y,
                LogicalRow::ChatItem { item: idx, line: i },
                content_area.x,
                end.max(content_area.x + 1),
                rl.soft_wrapped,
            );
            row_off += 1;
        }
        item_start += count;
    }

    if let Some(chip_line_idx) = welcome.chips_line_idx
        && chip_line_idx >= scroll_top + sticky_rows
        && chip_line_idx - scroll_top < view_h
    {
        let y = content_area.y + (chip_line_idx - scroll_top) as u16;
        for chip in &welcome.chip_spans {
            app.frame.launchpad_hit_rects.push((
                chip.action.clone(),
                Rect::new(content_area.x + chip.x_offset, y, chip.width, 1),
            ));
        }
    }

    render_formulas(frame, app, content_area, show_math);

    if reserve_rail {
        let rail_area = Rect::new(
            content_area.x + content_area.width,
            area.y,
            RAIL_WIDTH,
            area.height,
        );
        let at_bottom = app.viewport.auto_scroll || scroll_top >= max_scroll;
        if let Some(geo) = compute_rail_geometry(rail_area, &app.frame.timeline_snap, at_bottom) {
            app.frame
                .timeline_snap
                .save_targets(geo.window_start..geo.window_end, |turn| {
                    welcome_total_lines + app.item_cache.top(app.user_items[turn])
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

fn build_user_lines(text: &str, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    let user_style = Style::default().fg(theme.text).bg(theme.user_bg);
    let image_pill_style = Style::default()
        .fg(theme.info)
        .bg(theme.user_bg)
        .add_modifier(Modifier::BOLD);
    let prefix_first = Span::styled(
        "❯ ",
        Style::default()
            .fg(theme.accent)
            .bg(theme.user_bg)
            .add_modifier(Modifier::BOLD),
    );
    let prefix_cont = Span::styled("  ", Style::default().bg(theme.user_bg));

    let raw_lines: Vec<&str> = if text.is_empty() {
        vec![""]
    } else {
        text.split('\n').collect()
    };

    let mut max_link_group = 0u32;
    for (i, line) in raw_lines.iter().enumerate() {
        let pf = if i == 0 {
            Some(prefix_first.clone())
        } else {
            Some(prefix_cont.clone())
        };
        let spans = render_inline_pills(line, user_style, image_pill_style, false);
        let wrapped =
            wrap_spans_with_bare_links(spans, pf, Some(prefix_cont.clone()), width, theme);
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
        "● …",
        Style::default().fg(theme.text_dim),
    )))
}

fn collapsed_reasoning(lines: usize, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    wrap_styled_spans_rich(
        vec![Span::styled(
            ui_format!(
                "┆ 思考过程已折叠 ({lines} 行，按 Ctrl+O 展开)",
                "Reasoning folded ({lines} lines, Ctrl+O to expand)"
            ),
            Style::default()
                .fg(theme.text_dim)
                .add_modifier(Modifier::ITALIC),
        )],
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
