//! 对话流虚拟化渲染、Inline scrollback 行构建与流式 Markdown 增量前缀缓存。

use std::collections::HashMap;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::chrome::render_inline_pills;
use super::tool_card::{ToolGroupCtx, build_tool_lines, compute_tool_group_ctx};
use super::welcome::cached_welcome_section;
use crate::app::{
    AppState, AssistantRows, ChatItem, ItemRenderKey, NoticeLevel, ToolExtraMeta, truncate_display,
};
use crate::emphasis::EmphasisConfig;
use crate::markdown::{
    RenderedLine, extend_rendered_lines_reindexed, extend_rendered_lines_with_base,
    render_inline_line_rich, render_markdown_rich, wrap_spans_with_bare_links,
    wrap_styled_spans_rich,
};
use crate::reveal::RevealSlot;
use crate::selection::SelectionPane;
use crate::terminal::ScreenMode;
use crate::theme::Theme;
use crate::timeline_rail::{
    RAIL_MIN_TERMINAL_WIDTH, RAIL_MIN_TURNS, RAIL_WIDTH, build_timeline_snapshot,
    compute_rail_geometry, render_timeline_rail,
};

#[allow(clippy::too_many_arguments)]
fn build_item_lines(
    item: &ChatItem,
    extra: Option<&ToolExtraMeta>,
    group_ctx: ToolGroupCtx,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    show_thinking: bool,
    verbose_expanded: bool,
) -> Vec<RenderedLine> {
    let w = width.max(12);
    match item {
        ChatItem::User { text } => build_user_lines(text, w, theme),
        ChatItem::Assistant { reasoning, text } => build_assistant_lines(
            reasoning,
            if show_thinking {
                reasoning.as_str()
            } else {
                ""
            },
            text.as_str(),
            show_thinking,
            w,
            theme,
            emphasis,
        ),
        ChatItem::ToolCall {
            name,
            args_summary,
            status,
            output_preview,
            ..
        } => build_tool_lines(
            name,
            args_summary,
            *status,
            output_preview,
            extra,
            verbose_expanded,
            group_ctx,
            w,
            theme,
        ),
        ChatItem::Notice { level, text } => build_notice_lines(*level, text, w, theme, emphasis),
    }
}

/// 将单条已稳定完成的对话项渲染为可推送至 Inline 原生 scrollback 的渲染行序列（含超链接元数据）。
pub fn build_item_lines_for_scrollback(
    item: &ChatItem,
    extra: Option<&ToolExtraMeta>,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    show_thinking: bool,
    verbose_expanded: bool,
) -> Vec<RenderedLine> {
    build_item_lines(
        item,
        extra,
        ToolGroupCtx { is_group_end: true },
        width,
        theme,
        emphasis,
        show_thinking,
        verbose_expanded,
    )
}

/// 在完整条目切片上下文中将第 `idx` 条渲染为 Inline scrollback 行序列，保持连续工具卡片分组去空行与超链接元数据一致。
#[allow(clippy::too_many_arguments)]
pub fn build_item_lines_for_scrollback_at(
    items: &[ChatItem],
    idx: usize,
    tool_extras: &HashMap<String, ToolExtraMeta>,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    show_thinking: bool,
    verbose_expanded: bool,
) -> Vec<RenderedLine> {
    let Some(item) = items.get(idx) else {
        return Vec::new();
    };
    let (extra, group_ctx) = match item {
        ChatItem::ToolCall { id, .. } => (tool_extras.get(id), compute_tool_group_ctx(items, idx)),
        _ => (None, ToolGroupCtx { is_group_end: true }),
    };
    build_item_lines(
        item,
        extra,
        group_ctx,
        width,
        theme,
        emphasis,
        show_thinking,
        verbose_expanded,
    )
}

fn prepare_item(app: &mut AppState, idx: usize, width: usize) -> Option<Arc<Vec<RenderedLine>>> {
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
            if !streaming
                && cache
                    .stream
                    .as_ref()
                    .is_some_and(|s| s.generation == meta.generation)
            {
                cache.stream = None;
            }
            let vis_reason = if app.show_thinking {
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
            let folded = if !app.show_thinking && !reasoning.is_empty() {
                meta.reasoning_newlines + usize::from(!reasoning.ends_with('\n'))
            } else {
                0
            };
            key.reasoning_len = vis_reason.len();
            key.text_len = vis_text.len();
            key.folded_lines = folded;
            key.has_reasoning = !reasoning.is_empty();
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
                    true,
                );
                stream
                    .body
                    .update(vis_text, width, theme, &app.emphasis, false);
                let heading = (folded, reasoning.is_empty() && vis_text.is_empty());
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
            build_assistant_lines(
                reasoning,
                vis_reason,
                vis_text,
                app.show_thinking,
                width,
                theme,
                &app.emphasis,
            )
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
    let rows = Arc::new(lines);
    cache.insert_lines(idx, key, Arc::clone(&rows));
    Some(rows)
}

fn measure_row(app: &mut AppState, idx: usize, width: usize) -> usize {
    // 流式末项长度不通过 revision 驱动，必须单独检查显影进度。
    if let Some(height) = app.item_cache.measured_height(idx)
        && !(idx + 1 == app.items.len() && matches!(app.items[idx], ChatItem::Assistant { .. }))
    {
        return height;
    }
    prepare_item(app, idx, width);
    app.item_cache.measured_height(idx).unwrap_or_default()
}

pub(super) fn render_transcript(frame: &mut Frame<'_>, area: Rect, app: &mut AppState) {
    let total_items = app.items.len();
    let start_item = if app.viewport.screen_mode == ScreenMode::Inline {
        app.viewport.inline_committed_items.min(total_items)
    } else {
        0
    };
    let first_turn = app.user_items.partition_point(|&idx| idx < start_item);
    let user_turn_count = app.user_items.len() - first_turn;
    let reserve_rail = app.features.timeline_rail
        && app.viewport.screen_mode == ScreenMode::Fullscreen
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

    if app.viewport.screen_mode == ScreenMode::Inline
        && !app.items.is_empty()
        && start_item >= total_items
    {
        let hint = Line::from(vec![
            Span::styled(
                " ↑ 历史回复已归档至终端原生滚动区 ",
                Style::default().fg(app.theme.text_dim),
            ),
            Span::styled("│ F3 切回全屏", Style::default().fg(app.theme.accent)),
        ]);
        frame.buffer_mut().set_line(
            content_area.x,
            content_area.y + content_area.height.saturating_sub(1),
            &hint,
            content_area.width,
        );
        return;
    }

    // 全屏模式始终在顶部保留欢迎页序言；Inline 模式仅在空会话时于视口内渲染欢迎页
    let welcome = (app.viewport.screen_mode == ScreenMode::Fullscreen || app.items.is_empty())
        .then(|| cached_welcome_section(app, width_usize, usize::from(content_area.height)));
    let welcome_total_lines = welcome
        .as_ref()
        .map_or(0, |w| w.lines.len() + usize::from(start_item < total_items));
    // 在重新估算前记录锚点：窗口宽度、侧栏或折叠状态变化后仍显示同一条消息。
    let anchor = (!app.viewport.auto_scroll)
        .then(|| app.item_cache.anchor(app.viewport.scroll_from_top))
        .flatten();
    app.item_cache.configure(
        start_item,
        width_usize,
        app.emphasis,
        app.show_thinking,
        app.verbose_expanded,
    );
    app.item_cache.welcome_rows = welcome_total_lines;
    // 初次只写入常量成本的高度估计，不解析屏幕以外的 Markdown、Diff 或工具详情。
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
    let view = usize::from(content_area.height);
    let mut budget = view + view.min(12);
    if app.viewport.auto_scroll {
        // 从底部向上按真实高度填满一屏，绝不依赖尚未校正的历史估值。
        for idx in (start_item..total_items).rev() {
            budget = budget.saturating_sub(measure_row(app, idx, width_usize));
            if budget == 0 {
                break;
            }
        }
    } else {
        let anchor = anchor.filter(|&(i, _)| (start_item..total_items).contains(&i));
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
        // 回看时预热上方邻近条目；接近末尾则补足不足一屏的剩余空间。
        let mut above = budget.max(4);
        for idx in (start_item..first).rev() {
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
            start_item
        } else {
            app.item_cache.item_at(scroll_top - welcome_total_lines) + 1
        };
        app.frame.timeline_snap = build_timeline_snapshot(
            &app.user_items[first_turn..],
            welcome_total_lines,
            scroll_top,
            max_scroll,
            first_below,
            |i| app.item_cache.top(i),
        );
    }

    // 顶部吸顶轮次条（仅当活动 turn 首行已滚出视口上方且视口足够高时显示）
    let show_sticky = content_area.height >= 6
        && app.frame.timeline_snap.pinned_idx.is_some()
        && total_lines > content_area.height as usize;

    let buf = frame.buffer_mut();
    let sticky_rows: usize = if show_sticky {
        if let Some(pinned_idx) = app.frame.timeline_snap.pinned_idx
            && let ChatItem::User { text } = &app.items[app.user_items[first_turn + pinned_idx]]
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

    // Pass 2：二分定位仅取样/物化命中当前可见视口 `[vis_line_start .. vis_line_end)` 的条目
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
            let rl = welcome
                .as_ref()
                .and_then(|w| w.lines.get(line_idx))
                .unwrap_or(&empty_rl);
            let (end, _) = buf.set_line(content_area.x, y, &rl.line, content_area.width);
            app.frame
                .link_map
                .push_line_links(y, content_area.x, content_area.width, 0, &rl.links);
            app.frame.selection_geom.push_row(
                SelectionPane::Chat,
                y,
                content_area.x,
                end.max(content_area.x + 1),
                rl.soft_wrapped,
            );
            row_off += 1;
        }
    }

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
            let scope_id = if is_reasoning_part {
                base_scope
            } else {
                base_scope.saturating_add(1)
            };
            let y = content_area.y + row_off as u16;
            let (end, _) = buf.set_line(content_area.x, y, &rl.line, content_area.width);
            app.frame.link_map.push_line_links(
                y,
                content_area.x,
                content_area.width,
                scope_id,
                &rl.links,
            );
            app.frame.selection_geom.push_row(
                SelectionPane::Chat,
                y,
                content_area.x,
                end.max(content_area.x + 1),
                rl.soft_wrapped,
            );
            row_off += 1;
        }
        item_start += count;
    }

    if let Some(welcome) = welcome.as_ref()
        && let Some(chip_line_idx) = welcome.chips_line_idx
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

    // 2 列时间轴导轨绘制（使用同一份 timeline_snap 快照）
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
                    welcome_total_lines + app.item_cache.top(app.user_items[first_turn + turn])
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
    full_reasoning: &str,
    vis_reasoning: &str,
    vis_text: &str,
    show_thinking: bool,
    width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();

    let mut emitted_reasoning = false;
    if !full_reasoning.is_empty() {
        if show_thinking {
            if !vis_reasoning.is_empty() {
                let quote_w = width.saturating_sub(2).max(2);
                let r_lines = render_markdown_rich(vis_reasoning, quote_w, theme, emphasis);
                for rl in r_lines {
                    let mut spans = vec![Span::styled("┆ ", Style::default().fg(theme.text_dim))];
                    for s in rl.line.spans {
                        spans.push(Span::styled(
                            s.content,
                            s.style.fg(theme.text_dim).add_modifier(Modifier::ITALIC),
                        ));
                    }
                    out.push(RenderedLine {
                        line: Line::from(spans),
                        soft_wrapped: rl.soft_wrapped,
                        links: rl.links.iter().map(|l| l.shifted(2)).collect(),
                    });
                    emitted_reasoning = true;
                }
            }
        } else {
            let line_count = full_reasoning.lines().count().max(1);
            out.extend(collapsed_reasoning(line_count, width, theme));
            emitted_reasoning = true;
        }
    }

    if !vis_text.is_empty() {
        if emitted_reasoning {
            out.push(RenderedLine::hard(Line::raw("")));
        }
        extend_rendered_lines_reindexed(
            &mut out,
            render_markdown_rich(vis_text, width, theme, emphasis),
        );
    } else if full_reasoning.is_empty() {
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
            format!("┆ 思考过程已折叠 ({lines} 行，按 Ctrl+O 展开)"),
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
