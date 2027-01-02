// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Reusable GPUI preview widgets shared by `RenkuQuickLook` and embedded
//! Quick Look panes (such as `RenkuSpotLight`).

use crate::bridge::DecodedImage;
use crate::i18n::Catalog;
use crate::loader::indeterminate_bar_offset;
use crate::markdown::{InlineRun, InlineStyle, ListMarker, MarkdownBlock};
use crate::media::{MediaKind, format_short_duration};
use crate::providers::{PreviewBody, PreviewDocument};
use crate::syntax::HighlightSpan;
use gpui::{
    InteractiveElement, MouseButton, MouseDownEvent, ParentElement, RenderImage, Styled, Window,
    div, img, px, rgb, rgba,
};
use image::{Frame, RgbaImage};
use renku_kit::{
    AaCanvas, B_DARKEN_2_TINT, ControlLookMetrics, HaikuTheme, IconCache, ScrollBarState,
    aa_cache_key, cached_aa_image, renku_badge, renku_group_frame, renku_separator, tint_color,
};
use smallvec::smallvec;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

/// Shared rendering context passed to embedded Quick Look preview renderers.
pub struct EmbedRenderCtx<'a> {
    pub theme: &'a HaikuTheme,
    pub catalog: &'a Catalog,
    pub icons: &'a mut IconCache,
    pub scrollbar: &'a mut ScrollBarState,
}

/// Converts a decoded straight-alpha BGRA buffer into a GPUI `RenderImage`.
pub fn decoded_to_render_image(decoded: &DecodedImage) -> Option<Arc<RenderImage>> {
    let img = RgbaImage::from_raw(decoded.width, decoded.height, decoded.bgra.clone())?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(img)])))
}

/// Zero-copy conversion consuming an owned `DecodedImage` into a GPUI `RenderImage`
/// (avoids cloning 2–4 MiB BGRA buffers on every decoded video frame).
pub fn into_render_image(decoded: DecodedImage) -> Option<Arc<RenderImage>> {
    let img = RgbaImage::from_raw(decoded.width, decoded.height, decoded.bgra)?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(img)])))
}

/// Theme-aware secondary panel text color (blends cleanly toward `panel_bg`
/// in both Light and Dark themes rather than brightening in Dark mode).
pub fn muted_panel_text(theme: &HaikuTheme) -> u32 {
    blend_rgb(theme.panel_text, theme.panel_bg, 0.36)
}

/// Theme-aware secondary document text color (blends cleanly toward `doc_bg`).
pub fn muted_doc_text(theme: &HaikuTheme) -> u32 {
    blend_rgb(theme.doc_text, theme.doc_bg, 0.42)
}

fn blend_rgb(fg: u32, bg: u32, t: f32) -> u32 {
    let ch = |a: u32, b: u32, shift: u32| -> u32 {
        let fa = ((a >> shift) & 0xff) as f32;
        let fb = ((b >> shift) & 0xff) as f32;
        (fa + (fb - fa) * t).round().clamp(0.0, 255.0) as u32
    };
    (ch(fg, bg, 16) << 16) | (ch(fg, bg, 8) << 8) | ch(fg, bg, 0)
}

pub fn viewport_mat_bg(theme: &HaikuTheme) -> u32 {
    if theme.is_dark() {
        tint_color(theme.panel_bg, 1.18)
    } else {
        0xeaeaea
    }
}

/// Derives a WCAG 2.1 AA readable document accent color from the live system
/// accent (`theme.control_highlight`) against `theme.doc_bg` so links and
/// blockquote borders adapt cleanly to all 5 RenkuOS accent presets and custom
/// themes in both Light and Dark modes.
pub fn readable_doc_accent(theme: &HaikuTheme) -> u32 {
    let mut color = theme.control_highlight;
    if renku_kit::wcag_contrast_ratio(color, theme.doc_bg) >= 4.5 {
        return color;
    }
    let target = if theme.is_dark() { 0xffffff } else { 0x000000 };
    for step in 1..=10 {
        let candidate = blend_rgb(color, target, step as f32 * 0.08);
        if renku_kit::wcag_contrast_ratio(candidate, theme.doc_bg) >= 4.5 {
            return candidate;
        }
        color = candidate;
    }
    target
}

/// Computes the HiDPI font scale (`>= 1.0`) from a cached `HaikuTheme`.
pub fn theme_font_scale(theme: &HaikuTheme) -> f32 {
    if theme.plain_font_size.is_finite() {
        (theme.plain_font_size / 12.0).max(1.0)
    } else {
        1.0
    }
}

/// Computes `(box_px, radius_px)` for vector Markdown task-list checkboxes
/// scaled cleanly across 1x (12pt), 1.5x (18pt), and 2x (24pt) HiDPI densities.
pub fn task_checkbox_metrics(font_scale: f32) -> (f32, f32) {
    let scale = if font_scale.is_finite() {
        font_scale.max(1.0)
    } else {
        1.0
    };
    let box_px = (14.0 * scale).round();
    let radius_px = (3.5 * scale).round().max(3.0);
    (box_px, radius_px)
}

/// Builds an antialiased 24×24 vector checkmark glyph on a transparent `AaCanvas`
/// (zero dependency on Noto Sans missing Unicode ballot-box glyphs).
pub fn build_task_checkmark_canvas(color: u32) -> AaCanvas {
    let mut c = AaCanvas::new(24, 24, 0x000000, 0);
    c.stroke_line(5.0, 12.5, 10.0, 17.5, 2.8, color);
    c.stroke_line(10.0, 17.5, 19.0, 7.0, 2.8, color);
    c
}

/// Cached antialiased vector checkmark icon for checked Markdown task items.
pub fn cached_task_checkmark_icon(color: u32) -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0010, &(24u32, color));
    cached_aa_image(key, || build_task_checkmark_canvas(color))
}

/// Renders a crisp vector Markdown task-list checkbox (rounded square border,
/// accent fill + antialiased `AaCanvas` checkmark when checked, clean empty box
/// when unchecked), scaled by `font_scale`.
pub fn render_task_checkbox(theme: &HaikuTheme, checked: bool) -> gpui::Div {
    let scale = theme_font_scale(theme);
    let (box_px, radius_px) = task_checkbox_metrics(scale);
    let mt_px = (2.0 * scale).round();
    let accent = readable_doc_accent(theme);
    let unchecked_bg = if theme.is_dark() { 0x262a32 } else { 0xffffff };
    let unchecked_border = blend_rgb(accent, theme.doc_bg, 0.25);

    let mut box_el = div()
        .mt(px(mt_px))
        .w(px(box_px))
        .h(px(box_px))
        .flex_shrink_0()
        .rounded(px(radius_px))
        .border_1()
        .border_color(rgb(if checked { accent } else { unchecked_border }))
        .bg(rgb(if checked { accent } else { unchecked_bg }))
        .flex()
        .items_center()
        .justify_center();

    if checked {
        let check_fg = if renku_kit::wcag_contrast_ratio(0xffffff, accent) >= 3.0 {
            0xffffff
        } else {
            0x111111
        };
        let icon_px = (box_px - 3.0 * scale).max(9.0).round();
        box_el = box_el.child(
            img(cached_task_checkmark_icon(check_fg))
                .w(px(icon_px))
                .h(px(icon_px)),
        );
    }

    box_el
}

pub fn render_icon_slot(
    handle: Option<Arc<RenderImage>>,
    size_px: f32,
    fallback_bg: u32,
    fallback_text: &'static str,
) -> gpui::Div {
    if let Some(h) = handle {
        div()
            .w(px(size_px))
            .h(px(size_px))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(img(h).w(px(size_px)).h(px(size_px)))
    } else {
        div()
            .w(px(size_px))
            .h(px(size_px))
            .flex_shrink_0()
            .rounded(px(3.0))
            .bg(rgb(fallback_bg))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((size_px * 0.30).max(10.0)))
            .text_color(rgb(0xffffff))
            .child(fallback_text)
    }
}

pub fn render_compact_tool_button<F>(
    theme: &HaikuTheme,
    width_px: f32,
    content: gpui::Div,
    on_click: F,
) -> gpui::Div
where
    F: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
{
    let m = theme.metrics();
    let h = (m.sub_font + 13.0).ceil();
    let frame_tl = tint_color(theme.panel_bg, 1.33);
    let frame_br = tint_color(theme.panel_bg, 1.47);
    let is_dark = theme.is_dark();
    let bevel_tl = if is_dark {
        tint_color(theme.control_bg, 0.78)
    } else {
        0xf8f8f8
    };
    let bevel_br = if is_dark {
        tint_color(theme.control_bg, 1.24)
    } else {
        0xc6c6c6
    };
    let fill_top = tint_color(theme.control_bg, if is_dark { 0.88 } else { 0.68 });
    let fill_bot = tint_color(theme.control_bg, 1.01);

    div()
        .w(px(width_px))
        .h(px(h))
        .flex_shrink_0()
        .bg(rgb(fill_bot))
        .border_t_1()
        .border_l_1()
        .border_color(rgb(frame_tl))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, on_click)
        .child(
            div()
                .size_full()
                .border_b_1()
                .border_r_1()
                .border_color(rgb(frame_br))
                .child(
                    div()
                        .size_full()
                        .border_b_1()
                        .border_r_1()
                        .border_color(rgb(bevel_br))
                        .child(
                            div()
                                .size_full()
                                .border_t_1()
                                .border_l_1()
                                .border_color(rgb(bevel_tl))
                                .relative()
                                .child(
                                    div()
                                        .absolute()
                                        .top(px(0.0))
                                        .left(px(0.0))
                                        .w_full()
                                        .h(px((h - 4.0) * 0.5))
                                        .bg(rgb(fill_top)),
                                )
                                .child(
                                    div()
                                        .size_full()
                                        .relative()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(m.sub_font))
                                        .text_color(rgb(theme.control_text))
                                        .child(content),
                                ),
                        ),
                ),
        )
}

/// Pixel-exact Haiku downward popup triangle (7/5/3/1 px) with zero font glyph dependency.
pub fn render_down_chevron(color: u32) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .mt(px(1.0))
        .child(div().w(px(7.0)).h(px(1.0)).bg(rgb(color)))
        .child(div().w(px(5.0)).h(px(1.0)).bg(rgb(color)))
        .child(div().w(px(3.0)).h(px(1.0)).bg(rgb(color)))
        .child(div().w(px(1.0)).h(px(1.0)).bg(rgb(color)))
}

pub fn render_code_lines(
    theme: &HaikuTheme,
    catalog: &Catalog,
    scrollbar: &mut ScrollBarState,
    lines: &[Vec<HighlightSpan>],
    truncated: bool,
    vp_h: f32,
) -> gpui::Div {
    let m = theme.metrics();
    let line_h = (m.plain_font + 6.0).max(18.0);
    let visible = ((vp_h - 32.0) / line_h).floor().max(1.0) as usize;
    scrollbar.update_bounds(lines.len(), visible);

    let start = scrollbar.offset.min(lines.len());
    let end = (start + scrollbar.visible_items).min(lines.len());
    let mut col = div()
        .size_full()
        .bg(rgb(theme.doc_bg))
        .font_family("Noto Sans Mono")
        .px(px(14.0))
        .py(px(10.0))
        .flex()
        .flex_col()
        .overflow_hidden();

    let gutter_fg = muted_doc_text(theme);
    for (i, spans) in lines[start..end].iter().enumerate() {
        let line_no = start + i + 1;
        let mut row = div()
            .w_full()
            .h(px(line_h))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden()
            .child(
                div()
                    .w(px(40.0))
                    .pr(px(10.0))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_right()
                    .text_size(px(m.sub_font))
                    .text_color(rgb(gutter_fg))
                    .child(format!("{line_no}")),
            );
        let mut text_row = div()
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden();
        for span in spans {
            let mut el = div()
                .whitespace_nowrap()
                .text_size(px(m.plain_font))
                .text_color(rgb(span.fg_rgb));
            if span.bold {
                el = el.font_weight(gpui::FontWeight::BOLD);
            }
            if span.italic {
                el = el.italic();
            }
            text_row = text_row.child(el.child(span.text.clone()));
        }
        row = row.child(text_row);
        col = col.child(row);
    }

    if truncated && end >= lines.len() {
        col = col.child(
            div()
                .mt(px(6.0))
                .text_size(px(m.sub_font))
                .text_color(rgb(gutter_fg))
                .child(catalog.tr("Truncated at 64 KiB preview limit").to_string()),
        );
    }
    col
}

pub fn render_inline_runs(
    theme: &HaikuTheme,
    runs: &[InlineRun],
    font_size: f32,
    base_color: u32,
    force_bold: bool,
) -> gpui::Div {
    let is_dark = theme.is_dark();
    let link_color = readable_doc_accent(theme);
    let muted_color = blend_rgb(base_color, theme.doc_bg, 0.38);
    let pill_bg = if is_dark { 0x2c3038 } else { 0xf0f2f5 };
    let pill_border = if is_dark { 0x434955 } else { 0xd8dce2 };
    let code_fg = if is_dark { 0xe5c07b } else { 0xa626a4 };

    let mut container = div()
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_y(px(2.0));

    for run in runs {
        if run.style == InlineStyle::Code {
            container = container.child(
                div()
                    .mx(px(2.0))
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(pill_border))
                    .font_family("Noto Sans Mono")
                    .whitespace_nowrap()
                    .text_size(px((font_size - 1.0).max(10.5)))
                    .text_color(rgb(code_fg))
                    .child(run.text.clone()),
            );
            continue;
        }

        // Group adjacent words into compact ~24-char chunks so GPUI builds
        // ~4x fewer flex-wrap Divs per paragraph while preserving clean wrapping.
        let mut token = String::new();
        for ch in run.text.chars() {
            token.push(ch);
            if ch.is_whitespace() && token.len() >= 24 {
                container = container.child(style_inline_word(
                    std::mem::take(&mut token),
                    run.style,
                    font_size,
                    base_color,
                    link_color,
                    muted_color,
                    force_bold,
                ));
            }
        }
        if !token.is_empty() {
            container = container.child(style_inline_word(
                token,
                run.style,
                font_size,
                base_color,
                link_color,
                muted_color,
                force_bold,
            ));
        }
    }
    container
}

pub fn render_markdown_document(
    theme: &HaikuTheme,
    catalog: &Catalog,
    scrollbar: &mut ScrollBarState,
    blocks: &[MarkdownBlock],
    truncated: bool,
    vp_h: f32,
) -> gpui::Div {
    let m = theme.metrics();
    let is_dark = theme.is_dark();
    let visible_blocks = ((vp_h / 42.0).floor().max(3.0)) as usize;
    scrollbar.update_bounds(blocks.len(), visible_blocks);

    let start = scrollbar.offset.min(blocks.len());
    // Viewport-window rendered Markdown blocks (visible + modest buffer) instead
    // of building GPUI Div trees for every remaining block in the file.
    let end = start
        .saturating_add(visible_blocks.saturating_add(16))
        .min(blocks.len());
    let rule_color = if is_dark { 0x3b3f47 } else { 0xd8dce2 };
    let code_bg = if is_dark { 0x24272e } else { 0xf6f8fa };
    let code_hdr_bg = if is_dark { 0x2d313a } else { 0xebeff4 };
    let code_border = if is_dark { 0x404652 } else { 0xd0d7de };
    let accent = readable_doc_accent(theme);
    let quote_bg = if is_dark { 0x252a32 } else { 0xf4f7fb };
    let quote_fg = blend_rgb(theme.doc_text, theme.doc_bg, 0.28);
    let sub_fg = muted_doc_text(theme);

    let mut col = div()
        .size_full()
        .bg(rgb(theme.doc_bg))
        .px(px(18.0))
        .py(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_hidden();

    for block in &blocks[start..end] {
        match block {
            MarkdownBlock::Heading { level, runs } => {
                let (sz, show_rule) = match *level {
                    1 => (m.heading_font + 5.0, true),
                    2 => (m.heading_font + 2.0, true),
                    3 => (m.plain_font + 2.0, false),
                    _ => (m.plain_font + 1.0, false),
                };
                let mut h = div()
                    .w_full()
                    .flex_shrink_0()
                    .pt(px(if *level == 1 { 0.0 } else { 4.0 }))
                    .child(render_inline_runs(theme, runs, sz, theme.doc_text, true));
                if show_rule {
                    h = h.pb(px(5.0)).border_b_1().border_color(rgb(rule_color));
                }
                col = col.child(h);
            }
            MarkdownBlock::Paragraph { runs } => {
                col = col.child(div().w_full().flex_shrink_0().child(render_inline_runs(
                    theme,
                    runs,
                    m.plain_font + 0.5,
                    theme.doc_text,
                    false,
                )));
            }
            MarkdownBlock::CodeBlock { language, lines } => {
                let line_h = (m.plain_font + 4.5).max(16.5);
                let mut card = div()
                    .w_full()
                    .flex_shrink_0()
                    .rounded(px(4.0))
                    .bg(rgb(code_bg))
                    .border_1()
                    .border_color(rgb(code_border))
                    .flex()
                    .flex_col()
                    .overflow_hidden();

                if !language.is_empty() && language != "Plain Text" {
                    card = card.child(
                        div()
                            .w_full()
                            .px(px(10.0))
                            .py(px(3.0))
                            .bg(rgb(code_hdr_bg))
                            .border_b_1()
                            .border_color(rgb(code_border))
                            .text_size(px(m.sub_font))
                            .text_color(rgb(sub_fg))
                            .child(language.clone()),
                    );
                }

                let mut body = div()
                    .w_full()
                    .font_family("Noto Sans Mono")
                    .px(px(12.0))
                    .py(px(8.0))
                    .flex()
                    .flex_col();
                for line_spans in lines {
                    let mut line_row = div()
                        .w_full()
                        .h(px(line_h))
                        .flex()
                        .flex_row()
                        .items_center()
                        .overflow_hidden();
                    for span in line_spans {
                        let mut el = div()
                            .whitespace_nowrap()
                            .text_size(px((m.plain_font - 0.5).max(11.0)))
                            .text_color(rgb(span.fg_rgb));
                        if span.bold {
                            el = el.font_weight(gpui::FontWeight::BOLD);
                        }
                        if span.italic {
                            el = el.italic();
                        }
                        line_row = line_row.child(el.child(span.text.clone()));
                    }
                    body = body.child(line_row);
                }
                card = card.child(body);
                col = col.child(card);
            }
            MarkdownBlock::ListItem {
                depth,
                marker,
                runs,
            } => {
                let scale = theme_font_scale(theme);
                let indent = (4.0 + f32::from(*depth) * 16.0) * scale;
                let gap = (8.0 * scale).round();
                let marker_el = match marker {
                    ListMarker::Task { checked } => render_task_checkbox(theme, *checked),
                    ListMarker::Bullet => div()
                        .flex_shrink_0()
                        .min_w(px((14.0 * scale).round()))
                        .text_size(px(m.plain_font + 0.5))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(accent))
                        .child("•"),
                    ListMarker::Ordered(num) => div()
                        .flex_shrink_0()
                        .min_w(px((14.0 * scale).round()))
                        .text_size(px(m.plain_font + 0.5))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(accent))
                        .child(format!("{num}.")),
                };
                col = col.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .pl(px(indent.round()))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(gap))
                        .child(marker_el)
                        .child(div().flex_1().child(render_inline_runs(
                            theme,
                            runs,
                            m.plain_font + 0.5,
                            theme.doc_text,
                            false,
                        ))),
                );
            }
            MarkdownBlock::BlockQuote { runs } => {
                col = col.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .bg(rgb(quote_bg))
                        .rounded(px(3.0))
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .child(div().w(px(4.0)).flex_shrink_0().bg(rgb(accent)))
                        .child(
                            div()
                                .flex_1()
                                .px(px(12.0))
                                .py(px(8.0))
                                .italic()
                                .child(render_inline_runs(
                                    theme,
                                    runs,
                                    m.plain_font + 0.5,
                                    quote_fg,
                                    false,
                                )),
                        ),
                );
            }
            MarkdownBlock::Table { headers, rows } => {
                let mut tbl = div()
                    .w_full()
                    .flex_shrink_0()
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(rgb(code_border))
                    .flex()
                    .flex_col()
                    .overflow_hidden();

                if !headers.is_empty() {
                    let mut hdr_row = div()
                        .w_full()
                        .bg(rgb(code_hdr_bg))
                        .border_b_1()
                        .border_color(rgb(code_border))
                        .flex()
                        .flex_row();
                    for cell in headers {
                        hdr_row = hdr_row.child(
                            div()
                                .flex_1()
                                .px(px(10.0))
                                .py(px(6.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_size(px(m.plain_font))
                                .text_color(rgb(theme.doc_text))
                                .child(cell.clone()),
                        );
                    }
                    tbl = tbl.child(hdr_row);
                }

                for (r_idx, r) in rows.iter().enumerate() {
                    let mut body_row = div().w_full().flex().flex_row();
                    if r_idx + 1 < rows.len() {
                        body_row = body_row.border_b_1().border_color(rgb(rule_color));
                    }
                    if r_idx % 2 == 1 {
                        body_row = body_row.bg(rgb(code_bg));
                    }
                    for cell in r {
                        body_row = body_row.child(
                            div()
                                .flex_1()
                                .px(px(10.0))
                                .py(px(5.0))
                                .text_size(px(m.plain_font))
                                .text_color(rgb(theme.doc_text))
                                .child(cell.clone()),
                        );
                    }
                    tbl = tbl.child(body_row);
                }
                col = col.child(tbl);
            }
            MarkdownBlock::ThematicBreak => {
                col = col.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .py(px(4.0))
                        .child(renku_separator(theme)),
                );
            }
        }
    }

    if truncated {
        col = col.child(
            div()
                .mt(px(4.0))
                .text_size(px(m.sub_font))
                .text_color(rgb(sub_fg))
                .child(catalog.tr("Truncated at 64 KiB preview limit").to_string()),
        );
    }
    col
}

pub fn render_table_document(
    ctx: &mut EmbedRenderCtx<'_>,
    headers: &[String],
    rows: &[Vec<String>],
    numeric_cols: &[bool],
    truncated: bool,
    vp_h: f32,
) -> gpui::Div {
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    let scrollbar = &mut *ctx.scrollbar;
    let m = theme.metrics();
    let is_dark = theme.is_dark();
    let row_h = (m.plain_font + 12.0).max(24.0);
    let hdr_h = (m.plain_font + 14.0).max(26.0);
    let visible = ((vp_h - hdr_h - 16.0) / row_h).floor().max(1.0) as usize;
    scrollbar.update_bounds(rows.len(), visible);

    let start = scrollbar.offset.min(rows.len());
    let end = (start + scrollbar.visible_items).min(rows.len());
    let hdr_bg = if is_dark { 0x2c3039 } else { 0xeceff4 };
    let zebra_bg = if is_dark { 0x23262d } else { 0xf7f9fb };
    let grid_line = if is_dark { 0x383d47 } else { 0xd8dce2 };
    let muted_fg = muted_doc_text(theme);

    let mut hdr_row = div()
        .w_full()
        .h(px(hdr_h))
        .flex_shrink_0()
        .bg(rgb(hdr_bg))
        .border_b_1()
        .border_color(rgb(grid_line))
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .w(px(36.0))
                .h_full()
                .px(px(6.0))
                .flex_shrink_0()
                .border_r_1()
                .border_color(rgb(grid_line))
                .flex()
                .items_center()
                .justify_end()
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_fg))
                .child("#"),
        );
    for (c_idx, h_text) in headers.iter().enumerate() {
        let is_num = numeric_cols.get(c_idx).copied().unwrap_or(false);
        let mut cell = div()
            .flex_1()
            .min_w(px(54.0))
            .h_full()
            .px(px(8.0))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .font_weight(gpui::FontWeight::BOLD)
            .text_size(px(m.plain_font))
            .text_color(rgb(theme.doc_text));
        if is_num {
            cell = cell.justify_end();
        }
        if c_idx + 1 < headers.len() {
            cell = cell.border_r_1().border_color(rgb(grid_line));
        }
        hdr_row = hdr_row.child(cell.child(h_text.clone()));
    }

    let mut col = div()
        .size_full()
        .bg(rgb(theme.doc_bg))
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(hdr_row);

    for (offset_idx, r) in rows[start..end].iter().enumerate() {
        let row_num = start + offset_idx + 1;
        let mut row_div = div()
            .w_full()
            .h(px(row_h))
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(grid_line))
            .flex()
            .flex_row()
            .items_center();
        if offset_idx % 2 == 1 {
            row_div = row_div.bg(rgb(zebra_bg));
        }
        row_div = row_div.child(
            div()
                .w(px(36.0))
                .h_full()
                .px(px(6.0))
                .flex_shrink_0()
                .border_r_1()
                .border_color(rgb(grid_line))
                .flex()
                .items_center()
                .justify_end()
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_fg))
                .child(format!("{row_num}")),
        );
        for (c_idx, val) in r.iter().enumerate() {
            let is_num = numeric_cols.get(c_idx).copied().unwrap_or(false);
            let mut cell = div()
                .flex_1()
                .min_w(px(54.0))
                .h_full()
                .px(px(8.0))
                .flex()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(m.plain_font))
                .text_color(rgb(theme.doc_text));
            if is_num {
                cell = cell.justify_end();
            }
            if c_idx + 1 < r.len() {
                cell = cell.border_r_1().border_color(rgb(grid_line));
            }
            row_div = row_div.child(cell.child(val.clone()));
        }
        col = col.child(row_div);
    }

    if truncated && end >= rows.len() {
        col = col.child(
            div()
                .px(px(12.0))
                .py(px(6.0))
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_fg))
                .child(catalog.tr("Truncated at 64 KiB preview limit").to_string()),
        );
    }
    col
}

pub fn render_folder_entries(
    theme: &HaikuTheme,
    catalog: &Catalog,
    scrollbar: &mut ScrollBarState,
    sample_entries: &[(String, bool, String)],
    vp_h: f32,
) -> gpui::Div {
    let m = theme.metrics();
    let row_h = m.plain_font + 14.0;
    let visible = ((vp_h - 20.0) / row_h).floor().max(1.0) as usize;
    scrollbar.update_bounds(sample_entries.len(), visible);

    let start = scrollbar.offset.min(sample_entries.len());
    let end = (start + scrollbar.visible_items).min(sample_entries.len());
    let divider = if theme.is_dark() {
        tint_color(theme.doc_bg, 0.85)
    } else {
        tint_color(theme.doc_bg, 1.07)
    };
    let muted_fg = muted_doc_text(theme);
    let mut col = div()
        .size_full()
        .bg(rgb(theme.doc_bg))
        .flex()
        .flex_col()
        .overflow_hidden();
    for (name, is_dir, sz) in &sample_entries[start..end] {
        col = col.child(
            div()
                .w_full()
                .h(px(row_h))
                .flex_shrink_0()
                .px(px(14.0))
                .border_b_1()
                .border_color(rgb(divider))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_size(px(m.plain_font))
                        .text_color(rgb(theme.doc_text))
                        .child(if *is_dir {
                            format!("{name}/")
                        } else {
                            name.clone()
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(m.sub_font))
                        .text_color(rgb(muted_fg))
                        .child(catalog.tr(sz).to_string()),
                ),
        );
    }
    col
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataDisplayRow {
    Section(String),
    Pair(String, String),
    Empty(String),
}

fn friendly_metadata_attr_label(raw: &str, catalog: &Catalog) -> Option<String> {
    if matches!(
        raw,
        "BEOS:TYPE" | "BEOS:ICON" | "BEOS:M:STD_ICON" | "BEOS:L:STD_ICON" | "BEOS:PREF_APP"
    ) || raw.starts_with("_trk/")
    {
        return None;
    }
    let known = match raw {
        "META:name" => Some("Name"),
        "META:nickname" => Some("Nickname"),
        "META:email" => Some("Email"),
        "META:company" => Some("Company"),
        "META:wphone" => Some("Work Phone"),
        "META:hphone" => Some("Home Phone"),
        "META:fax" => Some("Fax"),
        "META:address" => Some("Address"),
        "META:city" => Some("City"),
        "META:state" => Some("State"),
        "META:zip" => Some("Postal Code"),
        "META:country" => Some("Country"),
        "META:group" => Some("Group"),
        "META:url" => Some("Website"),
        "MAIL:subject" => Some("Subject"),
        "MAIL:from" => Some("From"),
        "MAIL:to" => Some("To"),
        "MAIL:when" => Some("Date"),
        "Audio:Artist" => Some("Artist"),
        "Audio:Album" => Some("Album"),
        "Audio:Track" => Some("Track"),
        "Media:Title" => Some("Title"),
        "Media:Year" => Some("Year"),
        "SYS:PACKAGE" => Some("Package"),
        "SYS:PACKAGE_FILE" => Some("Package File"),
        _ => None,
    };
    Some(match known {
        Some(key) => catalog.tr(key).to_string(),
        None => raw.to_string(),
    })
}

/// Builds a flat, human-friendly list of metadata and file-attribute rows
/// suitable for scrollable display in both standalone Quick Look and Spotlight.
pub fn build_metadata_display_rows(
    details: &[(String, String)],
    bfs_attrs: &[(String, String)],
    catalog: &Catalog,
) -> Vec<MetadataDisplayRow> {
    let mut rows = Vec::with_capacity(details.len() + bfs_attrs.len() + 2);
    for (k, v) in details {
        let key = if k == "MIME Type" { "File Type" } else { k.as_str() };
        rows.push(MetadataDisplayRow::Pair(
            catalog.tr(key).to_string(),
            v.clone(),
        ));
    }

    let friendly_attrs: Vec<(String, String)> = bfs_attrs
        .iter()
        .filter_map(|(k, v)| {
            let label = friendly_metadata_attr_label(k, catalog)?;
            Some((label, v.clone()))
        })
        .collect();

    rows.push(MetadataDisplayRow::Section(
        catalog.tr("File Attributes").to_string(),
    ));
    if friendly_attrs.is_empty() {
        rows.push(MetadataDisplayRow::Empty(
            catalog.tr("No file attributes").to_string(),
        ));
    } else {
        for (k, v) in friendly_attrs {
            rows.push(MetadataDisplayRow::Pair(k, v));
        }
    }
    rows
}

fn metadata_row_height(m: &ControlLookMetrics) -> f32 {
    (m.plain_font + 10.0).max(24.0)
}

/// Computes how many metadata rows fit cleanly beneath the 48px icon header.
pub fn metadata_visible_rows(vp_h: f32, m: &ControlLookMetrics) -> usize {
    // 32px outer vertical padding + 48px icon header + 10px gap + 18px inner frame padding
    let chrome = 108.0;
    let avail = (vp_h - chrome).max(metadata_row_height(m));
    (avail / metadata_row_height(m)).floor().max(1.0) as usize
}

pub fn render_metadata_view(
    ctx: &mut EmbedRenderCtx<'_>,
    path: &Path,
    file_name: &str,
    details: &[(String, String)],
    bfs_attrs: &[(String, String)],
    vp_h: f32,
) -> gpui::Div {
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    let m = theme.metrics();
    let muted_fg = muted_panel_text(theme);
    let icon = ctx.icons.get_or_load(path, 48);

    let rows = build_metadata_display_rows(details, bfs_attrs, catalog);
    let visible = metadata_visible_rows(vp_h, &m);
    ctx.scrollbar.update_bounds(rows.len(), visible);

    let start = ctx.scrollbar.offset.min(rows.len());
    let end = (start + ctx.scrollbar.visible_items).min(rows.len());
    let row_h = metadata_row_height(&m);
    let divider = if theme.is_dark() {
        tint_color(theme.panel_bg, 0.78)
    } else {
        tint_color(theme.panel_bg, 1.16)
    };

    let mut rows_col = div().w_full().px(px(10.0)).py(px(6.0)).flex().flex_col();
    for (idx, row) in rows[start..end].iter().enumerate() {
        let el = match row {
            MetadataDisplayRow::Section(title) => {
                let mut sec = div()
                    .w_full()
                    .h(px(row_h))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_size(px(m.sub_font))
                    .text_color(rgb(muted_fg))
                    .child(title.clone());
                if idx > 0 {
                    sec = sec.border_t_1().border_color(rgb(divider));
                }
                sec
            }
            MetadataDisplayRow::Pair(k, v) => metadata_row(theme, k, v, row_h),
            MetadataDisplayRow::Empty(msg) => div()
                .w_full()
                .h(px(row_h))
                .flex_shrink_0()
                .flex()
                .items_center()
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_fg))
                .child(msg.clone()),
        };
        rows_col = rows_col.child(el);
    }

    div()
        .size_full()
        .bg(rgb(theme.panel_bg))
        .p(px(16.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(render_icon_slot(
                    icon,
                    48.0,
                    theme.control_highlight,
                    "FILE",
                ))
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(m.heading_font))
                        .text_color(rgb(theme.panel_text))
                        .child(file_name.to_string()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex_1()
                .overflow_hidden()
                .child(renku_group_frame(theme, rows_col)),
        )
}

pub fn render_pdf_fallback_sheet(
    ctx: &mut EmbedRenderCtx<'_>,
    path: &Path,
    file_name: &str,
    page: usize,
    total_pages: usize,
    summary_lines: &[String],
) -> gpui::Div {
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    ctx.scrollbar.update_bounds(0, 1);
    let m = theme.metrics();
    let mat_bg = viewport_mat_bg(theme);
    let border_col = tint_color(theme.panel_bg, B_DARKEN_2_TINT);
    let icon = ctx.icons.get_or_load(path, 48);
    let mut sheet = div()
        .max_w(px(440.0))
        .w_full()
        .mx(px(16.0))
        .bg(rgb(theme.doc_bg))
        .border_1()
        .border_color(rgb(border_col))
        .p(px(18.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(render_icon_slot(icon, 48.0, theme.control_highlight, "PDF"))
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_size(px(m.heading_font))
                                .text_color(rgb(theme.doc_text))
                                .child(file_name.to_string()),
                        )
                        .child(renku_badge(
                            theme,
                            format!(
                                "{} {} {} {}",
                                catalog.tr("Page"),
                                page + 1,
                                catalog.tr("of"),
                                total_pages.max(1)
                            ),
                        )),
                ),
        )
        .child(renku_separator(theme));
    for line in summary_lines {
        sheet = sheet.child(
            div()
                .text_size(px(m.plain_font))
                .text_color(rgb(theme.doc_text))
                .child(catalog.tr(line).to_string()),
        );
    }
    div()
        .size_full()
        .bg(rgb(mat_bg))
        .flex()
        .items_center()
        .justify_center()
        .child(sheet)
}

pub fn render_loading_stage(
    ctx: &mut EmbedRenderCtx<'_>,
    loading_path: &Path,
    started_at: Instant,
) -> gpui::Div {
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    ctx.scrollbar.update_bounds(0, 1);
    let m = theme.metrics();
    let is_dark = theme.is_dark();
    let mat_bg = viewport_mat_bg(theme);
    let track_bg = if is_dark {
        tint_color(theme.panel_bg, 1.32)
    } else {
        theme.doc_bg
    };
    let track_border = if is_dark {
        tint_color(theme.panel_bg, 0.72)
    } else {
        tint_color(theme.panel_bg, B_DARKEN_2_TINT)
    };
    let file_name = loading_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| loading_path.display().to_string());
    let icon = ctx.icons.get_or_load(loading_path, 48);

    const TRACK_W: f32 = 200.0;
    const TRACK_H: f32 = 12.0;
    const BAR_W: f32 = 66.0;
    let inner_w = TRACK_W - 2.0;
    let inner_h = TRACK_H - 2.0;
    let offset = indeterminate_bar_offset(started_at.elapsed().as_secs_f32(), inner_w, BAR_W);

    let progress_track = div()
        .w(px(TRACK_W))
        .h(px(TRACK_H))
        .rounded(px(3.0))
        .bg(rgb(track_bg))
        .border_1()
        .border_color(rgb(track_border))
        .overflow_hidden()
        .relative()
        .child(
            div()
                .absolute()
                .top(px(0.0))
                .left(px(offset))
                .w(px(BAR_W))
                .h(px(inner_h))
                .rounded(px(2.0))
                .bg(rgb(theme.control_highlight))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(div().w_full().h(px(inner_h * 0.45)).bg(rgba(0xffffff38)))
                .child(div().w_full().flex_1())
                .child(div().w_full().h(px(1.0)).bg(rgba(0x00000028))),
        );

    div()
        .size_full()
        .bg(rgb(mat_bg))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.0))
        .px(px(20.0))
        .child(render_icon_slot(
            icon,
            48.0,
            theme.control_highlight,
            "QL",
        ))
        .child(
            div()
                .max_w(px(420.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .text_size(px(m.heading_font))
                .text_color(rgb(theme.panel_text))
                .child(file_name),
        )
        .child(progress_track)
        .child(
            div()
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_panel_text(theme)))
                .child(catalog.tr("Loading…").to_string()),
        )
}

/// Renders a fit-to-pane image, animated GIF/WebP frame, SVG, font specimen,
/// or PDF page for embedded Quick Look surfaces (such as Spotlight).
pub fn render_fit_image_sheet(
    theme: &HaikuTheme,
    scrollbar: &mut ScrollBarState,
    img_dims: (u32, u32),
    handle: Arc<RenderImage>,
    sheet_bg: u32,
    vp_dims: (f32, f32),
    allow_upscale_fit: bool,
) -> gpui::Div {
    scrollbar.update_bounds(0, 1);
    let (img_w, img_h) = img_dims;
    let (vp_w, vp_h) = vp_dims;
    let mat_bg = viewport_mat_bg(theme);
    let border_col = tint_color(theme.panel_bg, B_DARKEN_2_TINT);
    let avail_w = (vp_w - 28.0).max(120.0);
    let avail_h = (vp_h - 24.0).max(120.0);
    let raw_fit = (avail_w / (img_w.max(1) as f32)).min(avail_h / (img_h.max(1) as f32));
    let fit = if allow_upscale_fit {
        raw_fit
    } else {
        raw_fit.min(1.0)
    };
    let draw_w = ((img_w as f32) * fit).max(32.0);
    let draw_h = ((img_h as f32) * fit).max(32.0);

    let sheet = div()
        .flex_shrink_0()
        .bg(rgb(sheet_bg))
        .border_1()
        .border_color(rgb(border_col))
        .child(img(handle).w(px(draw_w)).h(px(draw_h)));

    div()
        .size_full()
        .bg(rgb(mat_bg))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .child(sheet)
}

/// Non-autoplaying audio/video preview card for embedded Spotlight previews:
/// shows embedded cover art (or native HVIF icon), title/artist, duration, and
/// format metadata without opening a Media Kit playback session.
pub fn render_media_summary_card(
    ctx: &mut EmbedRenderCtx<'_>,
    doc: &PreviewDocument,
    cover_art: Option<Arc<RenderImage>>,
) -> gpui::Div {
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    ctx.scrollbar.update_bounds(0, 1);
    let m = theme.metrics();
    let PreviewBody::Media {
        kind,
        format_label,
        duration_us,
        codec_summary,
        title,
        artist,
        ..
    } = &doc.body
    else {
        return div().size_full().bg(rgb(viewport_mat_bg(theme)));
    };

    let stage_bg = 0x1e2126;
    let card_border = 0x343942;
    let primary_fg = 0xf0f2f5;
    let muted_fg = 0x9aa2b0;
    let art_el = if let Some(art) = cover_art {
        div()
            .w(px(144.0))
            .h(px(144.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(rgb(card_border))
            .overflow_hidden()
            .flex_shrink_0()
            .child(img(art).w(px(144.0)).h(px(144.0)))
    } else {
        let icon = ctx.icons.get_or_load(&doc.path, 64);
        div()
            .w(px(120.0))
            .h(px(120.0))
            .rounded(px(6.0))
            .bg(rgb(0x282c34))
            .border_1()
            .border_color(rgb(card_border))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(render_icon_slot(
                icon,
                64.0,
                theme.control_highlight,
                match kind {
                    MediaKind::Audio => "AUD",
                    MediaKind::Video => "VID",
                },
            ))
    };

    let heading = title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&doc.file_name)
        .to_string();
    let mut info = div()
        .flex_1()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .whitespace_nowrap()
                .overflow_hidden()
                .font_weight(gpui::FontWeight::BOLD)
                .text_size(px(m.heading_font))
                .text_color(rgb(primary_fg))
                .child(heading),
        );
    if let Some(a) = artist.as_deref().filter(|s| !s.is_empty()) {
        info = info.child(
            div()
                .whitespace_nowrap()
                .overflow_hidden()
                .text_size(px(m.plain_font))
                .text_color(rgb(muted_fg))
                .child(a.to_string()),
        );
    }
    if *duration_us > 0 {
        info = info.child(
            div()
                .mt(px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(m.plain_font))
                        .text_color(rgb(muted_fg))
                        .child(format!("{}:", catalog.tr("Duration"))),
                )
                .child(
                    div()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_size(px(m.plain_font))
                        .text_color(rgb(primary_fg))
                        .child(format_short_duration(*duration_us)),
                ),
        );
    }
    let meta_str = if !codec_summary.is_empty() && codec_summary != format_label {
        format!("{format_label} · {codec_summary}")
    } else {
        format!("{format_label} · {}", doc.size_label)
    };
    info = info.child(
        div()
            .mt(px(2.0))
            .whitespace_nowrap()
            .overflow_hidden()
            .text_size(px(m.sub_font))
            .text_color(rgb(muted_fg))
            .child(meta_str),
    );

    div()
        .size_full()
        .bg(rgb(stage_bg))
        .px(px(24.0))
        .py(px(18.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(22.0))
        .overflow_hidden()
        .child(art_el)
        .child(info)
}

/// High-level embedded Quick Look body renderer dispatching all `PreviewBody`
/// variants cleanly for Spotlight's inline preview pane.
pub fn render_embedded_document(
    ctx: &mut EmbedRenderCtx<'_>,
    doc: &PreviewDocument,
    rendered_image: Option<Arc<RenderImage>>,
    anim_frame_idx: usize,
    show_source: bool,
    vp_dims: (f32, f32),
) -> gpui::Div {
    let (_vp_w, vp_h) = vp_dims;
    let theme = ctx.theme;
    let catalog = ctx.catalog;
    let mat_bg = viewport_mat_bg(theme);
    let unable = || {
        div()
            .size_full()
            .bg(rgb(mat_bg))
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(muted_panel_text(theme)))
            .child(catalog.tr("Unable to preview file").to_string())
    };
    match &doc.body {
        PreviewBody::Image { image, .. } => match rendered_image {
            Some(h) => render_fit_image_sheet(
                theme,
                ctx.scrollbar,
                (image.width, image.height),
                h,
                theme.doc_bg,
                vp_dims,
                false,
            ),
            None => {
                ctx.scrollbar.update_bounds(0, 1);
                unable()
            }
        },
        PreviewBody::AnimatedImage { frames, .. } => {
            match (
                frames.get(anim_frame_idx).or_else(|| frames.first()),
                rendered_image,
            ) {
                (Some(frame), Some(h)) => render_fit_image_sheet(
                    theme,
                    ctx.scrollbar,
                    (frame.width, frame.height),
                    h,
                    theme.doc_bg,
                    vp_dims,
                    false,
                ),
                _ => {
                    ctx.scrollbar.update_bounds(0, 1);
                    unable()
                }
            }
        }
        PreviewBody::Svg {
            image,
            source_lines,
            truncated,
            ..
        } => {
            if show_source && !source_lines.is_empty() {
                render_code_lines(theme, catalog, ctx.scrollbar, source_lines, *truncated, vp_h)
            } else if let Some(h) = rendered_image {
                render_fit_image_sheet(
                    theme,
                    ctx.scrollbar,
                    (image.width, image.height),
                    h,
                    theme.doc_bg,
                    vp_dims,
                    false,
                )
            } else {
                ctx.scrollbar.update_bounds(0, 1);
                unable()
            }
        }
        PreviewBody::Font { specimen, .. } => match rendered_image {
            Some(h) => render_fit_image_sheet(
                theme,
                ctx.scrollbar,
                (specimen.width, specimen.height),
                h,
                theme.doc_bg,
                vp_dims,
                false,
            ),
            None => {
                ctx.scrollbar.update_bounds(0, 1);
                unable()
            }
        },
        PreviewBody::Table {
            headers,
            rows,
            numeric_cols,
            truncated,
            source_lines,
            ..
        } => {
            if show_source {
                render_code_lines(theme, catalog, ctx.scrollbar, source_lines, *truncated, vp_h)
            } else {
                render_table_document(ctx, headers, rows, numeric_cols, *truncated, vp_h)
            }
        }
        PreviewBody::Pdf {
            page,
            total_pages,
            rendered,
            summary_lines,
        } => match (rendered, rendered_image) {
            (Some(img_data), Some(h)) => render_fit_image_sheet(
                theme,
                ctx.scrollbar,
                (img_data.width, img_data.height),
                h,
                0xffffff,
                vp_dims,
                true,
            ),
            _ => render_pdf_fallback_sheet(
                ctx,
                &doc.path,
                &doc.file_name,
                *page,
                *total_pages,
                summary_lines,
            ),
        },
        PreviewBody::Text {
            lines, truncated, ..
        } => render_code_lines(theme, catalog, ctx.scrollbar, lines, *truncated, vp_h),
        PreviewBody::Markdown {
            blocks,
            source_lines,
            truncated,
            ..
        } => {
            if show_source {
                render_code_lines(theme, catalog, ctx.scrollbar, source_lines, *truncated, vp_h)
            } else {
                render_markdown_document(theme, catalog, ctx.scrollbar, blocks, *truncated, vp_h)
            }
        }
        PreviewBody::Media { .. } => render_media_summary_card(ctx, doc, rendered_image),
        PreviewBody::Folder {
            sample_entries, ..
        } => render_folder_entries(theme, catalog, ctx.scrollbar, sample_entries, vp_h),
        PreviewBody::Metadata { details, bfs_attrs } => {
            render_metadata_view(ctx, &doc.path, &doc.file_name, details, bfs_attrs, vp_h)
        }
    }
}

fn metadata_row(theme: &HaikuTheme, key: &str, value: &str, row_h: f32) -> gpui::Div {
    let m = theme.metrics();
    div()
        .w_full()
        .h(px(row_h))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .overflow_hidden()
        .child(
            div()
                .w(px(130.0))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(m.sub_font))
                .text_color(rgb(muted_panel_text(theme)))
                .child(key.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .text_size(px(m.plain_font))
                .text_color(rgb(theme.panel_text))
                .child(value.to_string()),
        )
}

fn style_inline_word(
    word: String,
    style: InlineStyle,
    font_size: f32,
    base_color: u32,
    link_color: u32,
    muted_color: u32,
    force_bold: bool,
) -> gpui::Div {
    let color = match style {
        InlineStyle::Link => link_color,
        InlineStyle::Strikethrough => muted_color,
        _ => base_color,
    };
    let mut el = div()
        .whitespace_nowrap()
        .text_size(px(font_size))
        .text_color(rgb(color));
    if force_bold || matches!(style, InlineStyle::Bold | InlineStyle::BoldItalic) {
        el = el.font_weight(gpui::FontWeight::BOLD);
    }
    if matches!(style, InlineStyle::Italic | InlineStyle::BoldItalic) {
        el = el.italic();
    }
    if style == InlineStyle::Link {
        el = el.underline();
    }
    if style == InlineStyle::Strikethrough {
        el = el.line_through();
    }
    el.child(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muted_panel_text_blends_toward_panel_bg_in_both_light_and_dark_themes() {
        let light = HaikuTheme::light();
        let dark = HaikuTheme::dark();
        let light_muted = muted_panel_text(&light);
        let dark_muted = muted_panel_text(&dark);
        // Light theme text is dark (0x000000) -> muted is lighter than text, darker than panel_bg
        assert!((light_muted & 0xff) > (light.panel_text & 0xff));
        assert!((light_muted & 0xff) < (light.panel_bg & 0xff));
        // Dark theme text is bright -> muted is darker than text, lighter than panel_bg
        assert!((dark_muted & 0xff) < (dark.panel_text & 0xff));
        assert!((dark_muted & 0xff) > (dark.panel_bg & 0xff));
    }

    #[test]
    fn metadata_rows_prettify_attrs_and_activate_scrollbar_in_compact_pane() {
        let catalog = Catalog::for_locale("en_US.UTF-8");
        let details = vec![
            ("File Type".to_string(), "application/x-person".to_string()),
            ("Size".to_string(), "0 B".to_string()),
            ("Permissions".to_string(), "0644".to_string()),
            ("Modified".to_string(), "2026-12-26 07:00".to_string()),
            (
                "Location".to_string(),
                "/boot/home/people/Alice".to_string(),
            ),
        ];
        let attrs = vec![
            ("BEOS:TYPE".to_string(), "application/x-person".to_string()),
            ("META:name".to_string(), "Alice Renku".to_string()),
            ("META:email".to_string(), "alice@renkuos.org".to_string()),
            ("META:company".to_string(), "RenkuOS".to_string()),
            ("META:wphone".to_string(), "+33 1 23 45 67 89".to_string()),
            ("SYS:PACKAGE".to_string(), "haiku-r1".to_string()),
        ];

        let rows = build_metadata_display_rows(&details, &attrs, &catalog);
        // Internal BEOS:TYPE is filtered out; META:* and SYS:PACKAGE are prettified.
        assert!(!rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, _) if k == "BEOS:TYPE")));
        assert!(rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, v) if k == "Name" && v == "Alice Renku")));
        assert!(rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, v) if k == "Email" && v == "alice@renkuos.org")));
        assert!(rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, v) if k == "Company" && v == "RenkuOS")));
        assert!(rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, v) if k == "Package" && v == "haiku-r1")));
        assert!(rows.iter().any(|r| matches!(r, MetadataDisplayRow::Section(s) if s == "File Attributes")));

        // Verify French localization of friendly metadata labels and section heading.
        let fr = Catalog::for_locale("fr_FR.UTF-8");
        let fr_rows = build_metadata_display_rows(&details, &attrs, &fr);
        assert!(fr_rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, _) if k == "Type de fichier")));
        assert!(fr_rows.iter().any(|r| matches!(r, MetadataDisplayRow::Section(s) if s == "Attributs du fichier")));
        assert!(fr_rows.iter().any(|r| matches!(r, MetadataDisplayRow::Pair(k, v) if k == "Nom" && v == "Alice Renku")));

        // In a 360px embedded Spotlight pane at 18px plain font, 11 rows must activate scrolling.
        let mut theme = HaikuTheme::light();
        theme.plain_font_size = 18.0;
        let visible = metadata_visible_rows(360.0, &theme.metrics());
        let mut sb = ScrollBarState::new();
        sb.update_bounds(rows.len(), visible);
        assert!(
            sb.is_scrollable(),
            "expected scrollable metadata pane for {} rows (visible={})",
            rows.len(),
            visible
        );
    }

    #[test]
    fn readable_doc_accent_follows_all_five_presets_with_wcag_aa_contrast() {
        use renku_kit::{AccentPreset, wcag_contrast_ratio};

        let mut dark_colors = Vec::new();
        for &preset in AccentPreset::ALL {
            for base in [HaikuTheme::light(), HaikuTheme::dark()] {
                let themed = base.with_accent(preset.rgb());
                let accent = readable_doc_accent(&themed);
                let ratio = wcag_contrast_ratio(accent, themed.doc_bg);
                assert!(
                    ratio >= 4.5,
                    "preset {:?} (dark={}) failed WCAG AA on doc_bg: {ratio:.2}:1",
                    preset,
                    themed.is_dark()
                );
                if themed.is_dark() {
                    dark_colors.push(accent);
                }
            }
        }
        // Distinct presets must not collapse to one hardcoded blue.
        assert_ne!(dark_colors[0], dark_colors[2]);
        assert_ne!(dark_colors[0], dark_colors[4]);
    }

    #[test]
    fn vector_task_checkbox_renders_crisp_checkmark_and_scales_across_hidpi() {
        let canvas = build_task_checkmark_canvas(0xffffff);
        // Corners remain transparent; stroke path has opaque white ink.
        assert_eq!(canvas.pixel(0, 0)[3], 0);
        assert_eq!(canvas.pixel(23, 23)[3], 0);
        assert!(
            canvas.pixel(10, 17)[3] > 200,
            "checkmark vertex pixel must have crisp ink alpha"
        );
        assert!(
            canvas.pixel(15, 11)[3] > 180,
            "checkmark ascending leg pixel must have crisp ink alpha"
        );

        assert_eq!(task_checkbox_metrics(1.0), (14.0, 4.0));
        assert_eq!(task_checkbox_metrics(1.5), (21.0, 5.0));
        assert_eq!(task_checkbox_metrics(2.0), (28.0, 7.0));
        assert_eq!(task_checkbox_metrics(f32::NAN), (14.0, 4.0));
        assert_eq!(task_checkbox_metrics(0.5), (14.0, 4.0));

        // Verify both checked and unchecked task items construct cleanly in Light & Dark themes.
        for base in [HaikuTheme::light(), HaikuTheme::dark()] {
            let mut themed = base;
            themed.plain_font_size = 18.0;
            let _checked = render_task_checkbox(&themed, true);
            let _unchecked = render_task_checkbox(&themed, false);
        }
    }
}
