// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Antialiased vector icons (`AaCanvas`, cached once) and shared Audio / Video
//! Quick Look player layout helpers (top-right volume capsule, bottom transport
//! bar with -15s / Play-Pause / +15s / scrubber / playback speed).

use gpui::{
    InteractiveElement, MouseButton, MouseDownEvent, ParentElement, RenderImage, Styled, Window,
    div, img, px, rgb,
};
use renku_kit::{AaCanvas, aa_cache_key, cached_aa_image};
use renku_quicklook::media::{
    MediaControlsState, format_media_timestamp, format_short_duration,
};
use std::f32::consts::PI;
use std::sync::Arc;

pub const CAPSULE_BG: u32 = 0x353840;
pub const CAPSULE_BORDER: u32 = 0x5c616d;
pub const TRACK_BG: u32 = 0x6d727e;
pub const TRACK_FILL: u32 = 0xf4f5f7;
pub const TEXT_PRIMARY: u32 = 0xf2f4f7;
pub const TEXT_MUTED: u32 = 0xa9aeb8;
pub const AUDIO_STAGE_BG: u32 = 0x24262b;
pub const VIDEO_STAGE_BG: u32 = 0x0b0c0f;
pub const ARTWORK_CARD_BG: u32 = 0xf0f0f2;

pub const VOLUME_CAPSULE_W: f32 = 176.0;
pub const VOLUME_CAPSULE_H: f32 = 36.0;
pub const VOLUME_TRACK_W: f32 = 108.0;
pub const VOLUME_RIGHT_MARGIN: f32 = 16.0;
pub const VOLUME_PAD_LEFT: f32 = 16.0;

pub const TRANSPORT_H: f32 = 48.0;
pub const TRANSPORT_SIDE_MARGIN: f32 = 20.0;
pub const TRANSPORT_PAD_X: f32 = 14.0;
pub const TRANSPORT_LEFT_CLUSTER_W: f32 = 170.0;
pub const TRANSPORT_RIGHT_CLUSTER_W: f32 = 114.0;

/// Exact window-space `(left_x, width)` of the top-right volume slider track.
pub fn volume_track_bounds(stage_left: f32, stage_w: f32) -> (f32, f32) {
    let pill_left = stage_left + stage_w - VOLUME_RIGHT_MARGIN - VOLUME_CAPSULE_W;
    (pill_left + VOLUME_PAD_LEFT, VOLUME_TRACK_W)
}

/// Exact window-space `(left_x, width)` of the bottom transport scrubber track.
pub fn timeline_track_bounds(stage_left: f32, stage_w: f32) -> (f32, f32) {
    let pill_left = stage_left + TRANSPORT_SIDE_MARGIN;
    let pill_w = (stage_w - TRANSPORT_SIDE_MARGIN * 2.0).max(320.0);
    let left = pill_left + TRANSPORT_PAD_X + TRANSPORT_LEFT_CLUSTER_W;
    let width = (pill_w - TRANSPORT_PAD_X * 2.0 - TRANSPORT_LEFT_CLUSTER_W - TRANSPORT_RIGHT_CLUSTER_W)
        .max(40.0);
    (left, width)
}

fn draw_arc_polyline(
    canvas: &mut AaCanvas,
    center: (f32, f32),
    r: f32,
    start_deg: f32,
    end_deg: f32,
    stroke: f32,
    color: u32,
) {
    let (cx, cy) = center;
    let steps = 28usize;
    let a0 = start_deg * PI / 180.0;
    let a1 = end_deg * PI / 180.0;
    let mut prev = (cx + r * a0.cos(), cy + r * a0.sin());
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let a = a0 + (a1 - a0) * t;
        let cur = (cx + r * a.cos(), cy + r * a.sin());
        canvas.stroke_line(prev.0, prev.1, cur.0, cur.1, stroke, color);
        prev = cur;
    }
}

pub fn cached_music_note_artwork() -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0001, &(200u32, ARTWORK_CARD_BG));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(200, 200, ARTWORK_CARD_BG, 255);
        let note_col = 0xc9ccd2;

        // Left & right slightly oval note heads (layered circles for smooth classic silhouette)
        c.fill_circle(63.0, 146.0, 17.5, note_col);
        c.fill_circle(58.0, 148.0, 15.5, note_col);
        c.fill_circle(127.0, 134.0, 17.5, note_col);
        c.fill_circle(122.0, 136.0, 15.5, note_col);

        // Twin vertical stems
        c.stroke_line(76.0, 66.0, 76.0, 145.0, 9.5, note_col);
        c.stroke_line(140.0, 52.0, 140.0, 133.0, 9.5, note_col);

        // Slanted top beam (two triangles + interior diagonal seal for seamless solid fill)
        let p0 = (71.3, 56.0);
        let p1 = (144.7, 40.0);
        let p2 = (144.7, 62.0);
        let p3 = (71.3, 78.0);
        c.fill_triangle(p0, p1, p2, note_col);
        c.fill_triangle(p0, p2, p3, note_col);
        c.stroke_line(73.5, 57.5, 142.5, 60.5, 3.0, note_col);
        c
    })
}

pub fn cached_play_icon() -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0002, &(22u32, TEXT_PRIMARY));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(22, 22, 0x000000, 0);
        c.fill_triangle((5.5, 3.0), (18.5, 11.0), (5.5, 19.0), TEXT_PRIMARY);
        c
    })
}

pub fn cached_pause_icon() -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0003, &(22u32, TEXT_PRIMARY));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(22, 22, 0x000000, 0);
        c.stroke_line(7.2, 4.0, 7.2, 18.0, 3.6, TEXT_PRIMARY);
        c.stroke_line(14.8, 4.0, 14.8, 18.0, 3.6, TEXT_PRIMARY);
        c
    })
}

pub fn cached_skip_arrow_icon(forward: bool) -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0004, &(26u32, forward, TEXT_PRIMARY));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(26, 26, 0x000000, 0);
        let cx = 13.0;
        let cy = 14.0;
        let r = 9.5;
        if forward {
            // Clockwise arc ending near top-right with right-pointing arrowhead
            draw_arc_polyline(&mut c, (cx, cy), r, -55.0, 245.0, 1.8, TEXT_PRIMARY);
            c.fill_triangle((13.0, 1.5), (18.0, 4.8), (13.2, 7.8), TEXT_PRIMARY);
        } else {
            // Counter-clockwise arc ending near top-left with left-pointing arrowhead
            draw_arc_polyline(&mut c, (cx, cy), r, -65.0, 235.0, 1.8, TEXT_PRIMARY);
            c.fill_triangle((13.0, 1.5), (8.0, 4.8), (12.8, 7.8), TEXT_PRIMARY);
        }
        c
    })
}

pub fn cached_speaker_icon(muted: bool) -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0005, &(22u32, muted, TEXT_PRIMARY));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(22, 22, 0x000000, 0);
        // Speaker body + cone
        c.stroke_line(4.0, 8.5, 4.0, 13.5, 3.5, TEXT_PRIMARY);
        c.fill_triangle((4.5, 11.0), (11.5, 5.0), (11.5, 17.0), TEXT_PRIMARY);
        if muted {
            c.stroke_line(14.0, 7.5, 19.5, 14.5, 1.9, TEXT_MUTED);
            c.stroke_line(19.5, 7.5, 14.0, 14.5, 1.9, TEXT_MUTED);
        } else {
            draw_arc_polyline(&mut c, (11.2, 11.0), 4.2, -45.0, 45.0, 1.6, TEXT_PRIMARY);
            draw_arc_polyline(&mut c, (11.2, 11.0), 7.4, -48.0, 48.0, 1.6, TEXT_PRIMARY);
        }
        c
    })
}

pub fn cached_speed_gauge_icon() -> Arc<RenderImage> {
    let key = aa_cache_key(0x514c_0006, &(22u32, TEXT_PRIMARY));
    cached_aa_image(key, || {
        let mut c = AaCanvas::new(22, 22, 0x000000, 0);
        let cx = 11.0;
        let cy = 11.0;
        // Full outer dial ring
        draw_arc_polyline(&mut c, (cx, cy), 8.6, 0.0, 360.0, 1.6, TEXT_PRIMARY);
        // Subtle tick marks along upper arc
        for deg in [-150.0f32, -120.0, -90.0, -60.0, -30.0] {
            let a = deg * PI / 180.0;
            c.stroke_line(
                cx + 5.8 * a.cos(),
                cy + 5.8 * a.sin(),
                cx + 7.2 * a.cos(),
                cy + 7.2 * a.sin(),
                1.2,
                TEXT_MUTED,
            );
        }
        // Center hub + speedometer needle pointing upper-right
        c.fill_circle(cx, cy + 1.0, 1.8, TEXT_PRIMARY);
        c.stroke_line(cx, cy + 1.0, cx + 4.8, cy - 3.6, 1.7, TEXT_PRIMARY);
        c
    })
}

/// Renders the shared floating top-right Volume Capsule (slider + speaker mute button).
pub fn render_volume_capsule<FVol, FMute>(
    controls: &MediaControlsState,
    on_volume_down: FVol,
    on_mute_click: FMute,
) -> gpui::Div
where
    FVol: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    FMute: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
{
    let vol = controls.effective_volume();
    let fill_w = (VOLUME_TRACK_W * vol).clamp(0.0, VOLUME_TRACK_W);
    let knob_d = 14.0f32;
    let knob_left = (fill_w - knob_d * 0.5).clamp(0.0, VOLUME_TRACK_W - knob_d);
    let speaker = cached_speaker_icon(controls.muted || vol <= 0.005);

    div()
        .w(px(VOLUME_CAPSULE_W))
        .h(px(VOLUME_CAPSULE_H))
        .rounded(px(18.0))
        .bg(rgb(CAPSULE_BG))
        .border_1()
        .border_color(rgb(CAPSULE_BORDER))
        .px(px(VOLUME_PAD_LEFT))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        // Stop clicks from bubbling into the video canvas play/pause click handler
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w(px(VOLUME_TRACK_W))
                .h(px(24.0))
                .relative()
                .flex()
                .items_center()
                .on_mouse_down(MouseButton::Left, on_volume_down)
                .child(
                    div()
                        .w(px(VOLUME_TRACK_W))
                        .h(px(4.5))
                        .rounded(px(2.25))
                        .bg(rgb(TRACK_BG))
                        .overflow_hidden()
                        .child(
                            div()
                                .w(px(fill_w))
                                .h_full()
                                .rounded(px(2.25))
                                .bg(rgb(TRACK_FILL)),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(knob_left))
                        .top(px((24.0 - knob_d) * 0.5))
                        .w(px(knob_d))
                        .h(px(knob_d))
                        .rounded(px(knob_d * 0.5))
                        .bg(rgb(TRACK_FILL))
                        .border_1()
                        .border_color(rgb(0xd4d7de)),
                ),
        )
        .child(
            div()
                .w(px(24.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, on_mute_click)
                .child(img(speaker).w(px(20.0)).h(px(20.0))),
        )
}

/// Renders the shared floating bottom Transport Bar (`-15s`, `▶/⏸`, `+15s`, time, scrubber, duration, speed).
#[allow(clippy::too_many_arguments)]
pub fn render_transport_capsule<FBack, FPlay, FFwd, FScrub, FSpeed>(
    controls: &MediaControlsState,
    track_width: f32,
    on_skip_back: FBack,
    on_toggle_play: FPlay,
    on_skip_fwd: FFwd,
    on_scrub_down: FScrub,
    on_cycle_speed: FSpeed,
) -> gpui::Div
where
    FBack: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    FPlay: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    FFwd: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    FScrub: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    FSpeed: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
{
    let frac = controls.progress_fraction();
    let track_w = track_width.max(40.0);
    let fill_w = (track_w * frac).clamp(0.0, track_w);
    let knob_d = 14.0f32;
    let knob_left = (fill_w - knob_d * 0.5).clamp(0.0, track_w - knob_d);

    let play_img = if controls.playing {
        cached_pause_icon()
    } else {
        cached_play_icon()
    };
    let back_img = cached_skip_arrow_icon(false);
    let fwd_img = cached_skip_arrow_icon(true);

    let font_scale = (renku_kit::HaikuTheme::from_system().plain_font_size / 12.0).max(1.0);
    let speed_el = if controls.is_default_speed() {
        div()
            .w(px(36.0))
            .h(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, on_cycle_speed)
            .child(img(cached_speed_gauge_icon()).w(px(21.0)).h(px(21.0)))
    } else {
        div()
            .w(px((36.0 * font_scale).round()))
            .h(px((24.0 * font_scale).round()))
            .rounded(px(12.0))
            .bg(rgb(0x4c515d))
            .border_1()
            .border_color(rgb(0x767c8a))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((10.5 * font_scale).round()))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(rgb(TEXT_PRIMARY))
            .on_mouse_down(MouseButton::Left, on_cycle_speed)
            .child(controls.speed_label())
    };

    div()
        .w_full()
        .h(px(TRANSPORT_H))
        .rounded(px(24.0))
        .bg(rgb(CAPSULE_BG))
        .border_1()
        .border_color(rgb(CAPSULE_BORDER))
        .px(px(TRANSPORT_PAD_X))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        // Stop clicks from bubbling into the video canvas play/pause click handler
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        // -15s button
        .child(
            div()
                .w(px(28.0))
                .h(px(28.0))
                .flex_shrink_0()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, on_skip_back)
                .child(img(back_img).w(px(26.0)).h(px(26.0)))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .pt(px(2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(8.5))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child("15"),
                ),
        )
        // Play / Pause button
        .child(
            div()
                .w(px(28.0))
                .h(px(28.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, on_toggle_play)
                .child(img(play_img).w(px(20.0)).h(px(20.0))),
        )
        // +15s button
        .child(
            div()
                .w(px(28.0))
                .h(px(28.0))
                .flex_shrink_0()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, on_skip_fwd)
                .child(img(fwd_img).w(px(26.0)).h(px(26.0)))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .pt(px(2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(8.5))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child("15"),
                ),
        )
        // Elapsed timestamp
        .child(
            div()
                .w(px((46.0 * font_scale).round()))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_right()
                .text_size(px((12.5 * font_scale).round()))
                .text_color(rgb(TEXT_MUTED))
                .child(format_media_timestamp(controls.position_us)),
        )
        // Interactive seek scrubber
        .child(
            div()
                .w(px(track_w))
                .h(px(28.0))
                .flex_shrink_0()
                .relative()
                .flex()
                .items_center()
                .on_mouse_down(MouseButton::Left, on_scrub_down)
                .child(
                    div()
                        .w(px(track_w))
                        .h(px(5.0))
                        .rounded(px(2.5))
                        .bg(rgb(TRACK_BG))
                        .overflow_hidden()
                        .child(
                            div()
                                .w(px(fill_w))
                                .h_full()
                                .rounded(px(2.5))
                                .bg(rgb(TRACK_FILL)),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(knob_left))
                        .top(px((28.0 - knob_d) * 0.5))
                        .w(px(knob_d))
                        .h(px(knob_d))
                        .rounded(px(knob_d * 0.5))
                        .bg(rgb(TRACK_FILL))
                        .border_1()
                        .border_color(rgb(0xd4d7de)),
                ),
        )
        // Total duration timestamp
        .child(
            div()
                .w(px((46.0 * font_scale).round()))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_left()
                .text_size(px((12.5 * font_scale).round()))
                .text_color(rgb(TEXT_MUTED))
                .child(format_media_timestamp(controls.duration_us)),
        )
        // Playback speed toggle
        .child(speed_el)
}

/// Renders the Audio Quick Look template (matching the reference sound layout):
/// top-right volume capsule, centered-left square artwork card, centered-right
/// `Duration : M:SS` & subtle metadata, and full-width bottom transport bar.
#[allow(clippy::too_many_arguments)]
pub fn render_audio_stage(
    artwork: Option<Arc<RenderImage>>,
    title: Option<&str>,
    artist: Option<&str>,
    duration_label: &str,
    duration_us: i64,
    stream_meta: Option<&str>,
    unavailable_msg: Option<&str>,
    volume_capsule: gpui::Div,
    transport_capsule: gpui::Div,
) -> gpui::Div {
    let font_scale = (renku_kit::HaikuTheme::from_system().plain_font_size / 12.0).max(1.0);
    let art_img = artwork.unwrap_or_else(cached_music_note_artwork);
    let mut info_col = div()
        .flex()
        .flex_col()
        .items_start()
        .justify_center()
        .gap(px(8.0))
        .max_w(px((360.0 * font_scale).round()));

    if let Some(t) = title {
        info_col = info_col.child(
            div()
                .text_size(px((17.0 * font_scale).round()))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(rgb(TEXT_PRIMARY))
                .child(t.to_string()),
        );
    }
    if let Some(a) = artist {
        info_col = info_col.child(
            div()
                .text_size(px((13.5 * font_scale).round()))
                .text_color(rgb(TEXT_MUTED))
                .child(a.to_string()),
        );
    }

    info_col = info_col.child(
        div()
            .flex()
            .flex_row()
            .items_baseline()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px((17.0 * font_scale).round()))
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!("{duration_label}:")),
            )
            .child(
                div()
                    .text_size(px((17.0 * font_scale).round()))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(format_short_duration(duration_us)),
            ),
    );

    if let Some(meta) = stream_meta
        && !meta.is_empty()
    {
        info_col = info_col.child(
            div()
                .mt(px(2.0))
                .text_size(px((12.0 * font_scale).round()))
                .text_color(rgb(0x888d99))
                .child(meta.to_string()),
        );
    }
    if let Some(msg) = unavailable_msg {
        info_col = info_col.child(
            div()
                .mt(px(4.0))
                .text_size(px((12.0 * font_scale).round()))
                .text_color(rgb(0xd4a46a))
                .child(msg.to_string()),
        );
    }

    div()
        .size_full()
        .relative()
        .bg(rgb(AUDIO_STAGE_BG))
        .flex()
        .flex_col()
        .justify_between()
        .overflow_hidden()
        // Top-right floating volume capsule
        .child(
            div()
                .w_full()
                .pt(px(14.0))
                .pr(px(VOLUME_RIGHT_MARGIN))
                .flex()
                .flex_row()
                .justify_end()
                .child(volume_capsule),
        )
        // Center artwork + duration/metadata row
        .child(
            div()
                .flex_1()
                .w_full()
                .px(px(48.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(44.0))
                .child(
                    div()
                        .w(px(204.0))
                        .h(px(204.0))
                        .flex_shrink_0()
                        .bg(rgb(ARTWORK_CARD_BG))
                        .border_1()
                        .border_color(rgb(0x3f434c))
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(img(art_img).w(px(204.0)).h(px(204.0))),
                )
                .child(info_col),
        )
        // Bottom full-width transport capsule
        .child(
            div()
                .w_full()
                .px(px(TRANSPORT_SIDE_MARGIN))
                .pb(px(16.0))
                .child(transport_capsule),
        )
}

/// Renders the Video Quick Look template (matching the reference video layout):
/// full-bleed dark video stage with aspect-preserving GPU frame, floating top-right
/// volume capsule, and floating bottom transport bar overlaid on the lower edge.
#[allow(clippy::too_many_arguments)]
pub fn render_video_stage<FCanvasClick>(
    video_frame: Option<(Arc<RenderImage>, u32, u32)>,
    stage_w: f32,
    stage_h: f32,
    fallback_msg: &str,
    on_canvas_click: FCanvasClick,
    volume_capsule: gpui::Div,
    transport_capsule: gpui::Div,
) -> gpui::Div
where
    FCanvasClick: Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
{
    let video_el = if let Some((handle, fw, fh)) = video_frame {
        let scale = (stage_w / (fw.max(1) as f32)).min(stage_h / (fh.max(1) as f32));
        let draw_w = ((fw as f32) * scale).max(32.0);
        let draw_h = ((fh as f32) * scale).max(32.0);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(img(handle).w(px(draw_w)).h(px(draw_h)))
    } else {
        let font_scale = (renku_kit::HaikuTheme::from_system().plain_font_size / 12.0).max(1.0);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((14.0 * font_scale).round()))
            .text_color(rgb(TEXT_MUTED))
            .child(fallback_msg.to_string())
    };

    div()
        .size_full()
        .relative()
        .bg(rgb(VIDEO_STAGE_BG))
        .overflow_hidden()
        .child(video_el.on_mouse_down(MouseButton::Left, on_canvas_click))
        // Floating top-right volume capsule
        .child(
            div()
                .absolute()
                .top(px(14.0))
                .right(px(VOLUME_RIGHT_MARGIN))
                .child(volume_capsule),
        )
        // Floating bottom transport bar overlaid on video
        .child(
            div()
                .absolute()
                .bottom(px(16.0))
                .left(px(TRANSPORT_SIDE_MARGIN))
                .right(px(TRANSPORT_SIDE_MARGIN))
                .child(transport_capsule),
        )
}
