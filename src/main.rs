// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#![forbid(unsafe_code)]

//! RenkuOS Quick Look (`Space` Preview in Tracker) built on GPUI (`gpui.rs`)
//! and `renku-kit` (authentic Haiku Interface Kit widgets).

mod media_ui;
mod ui;

use crate::ui::QuickLookView;
use gpui::{AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_renku::RenkuPlatform;
use renku_kit::HaikuTheme;
use renku_quicklook::i18n::{APP_SIGNATURE, Catalog};
use renku_quicklook::providers::{PreviewBody, PreviewOptions, QuickLookEngine};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

/// Computes the initial Quick Look window `(width, height)` scaled by the live
/// system `font_scale` (`1.0..=2.0`) and clamped to the primary display bounds
/// so the window never overflows smaller screens or 18pt–2x HiDPI sessions.
pub fn default_window_size(display_size: Option<(f32, f32)>, font_scale: f32) -> (f32, f32) {
    let scale = if font_scale.is_finite() {
        font_scale.clamp(1.0, 2.0)
    } else {
        1.0
    };
    let desired_w = (940.0 * scale).round();
    let desired_h = (620.0 * scale).round();
    let (max_w, max_h) = display_size
        .map(|(w, h)| ((w - 48.0).max(520.0), (h - 96.0).max(400.0)))
        .unwrap_or((940.0, 620.0));
    (desired_w.min(max_w), desired_h.min(max_h))
}

fn print_help() {
    println!("RenkuQuickLook — Space-bar file previewer for RenkuOS");
    println!();
    println!("Usage: renku-quicklook [options] <path>");
    println!("  --page <N>               Initial PDF page (1-indexed)");
    println!("  --locale <locale>        Override locale (e.g. fr_FR.UTF-8)");
    println!("  --inspect                Inspect preview provider output for each given path");
    println!("  --headless-frames <N>    Render N frames headlessly for GPU verification");
    println!("  -h, --help               Show this help message");
}

fn run_inspect(paths: &[PathBuf]) {
    let _app = renku_window::App::init("application/x-vnd.RenkuOS-QuickLookInspect").ok();
    let mut engine = QuickLookEngine::default_renku();
    let cancel = AtomicBool::new(false);
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        match engine.load_preview_with_options(path, PreviewOptions::default(), &cancel) {
            None => println!("NONE      | -                | failed to load | {name}"),
            Some(doc) => {
                let (kind, detail) = match &doc.body {
                    PreviewBody::Image { image, original_dims } => {
                        let (ow, oh) = original_dims.unwrap_or((image.width, image.height));
                        (
                            "IMAGE",
                            format!(
                                "{}x{} (orig {}x{}, bgra={}B, trans={})",
                                image.width,
                                image.height,
                                ow,
                                oh,
                                image.bgra.len(),
                                image.translator_name
                            ),
                        )
                    }
                    PreviewBody::AnimatedImage { frames, original_dims, .. } => {
                        let (fw, fh) = frames.first().map(|f| (f.width, f.height)).unwrap_or((0, 0));
                        (
                            "ANIM",
                            format!(
                                "{} frames, orig {}x{}, frame0={}x{}",
                                frames.len(),
                                original_dims.0,
                                original_dims.1,
                                fw,
                                fh
                            ),
                        )
                    }
                    PreviewBody::Svg { image, original_dims, source_lines, .. } => (
                        "SVG",
                        format!(
                            "{}x{} (orig {}x{}, src_lines={})",
                            image.width,
                            image.height,
                            original_dims.0,
                            original_dims.1,
                            source_lines.len()
                        ),
                    ),
                    PreviewBody::Font { family, style, glyph_count, specimen, .. } => (
                        "FONT",
                        format!(
                            "{family} {style}, glyphs={glyph_count}, specimen={}x{}",
                            specimen.width, specimen.height
                        ),
                    ),
                    PreviewBody::Table { total_rows, total_cols, truncated, .. } => (
                        "TABLE",
                        format!("{total_rows} rows x {total_cols} cols, trunc={truncated}"),
                    ),
                    PreviewBody::Pdf { page, total_pages, rendered, .. } => (
                        "PDF",
                        match rendered {
                            Some(img) => format!(
                                "page {}/{total_pages}, rendered={}x{} (bgra={}B, engine={})",
                                page + 1,
                                img.width,
                                img.height,
                                img.bgra.len(),
                                img.translator_name
                            ),
                            None => format!("page {}/{total_pages}, rendered=false", page + 1),
                        },
                    ),
                    PreviewBody::Text { language_name, lines, truncated, total_lines } => {
                        let colors: HashSet<u32> = lines
                            .iter()
                            .flat_map(|l| l.iter().map(|s| s.fg_rgb))
                            .collect();
                        (
                            "TEXT",
                            format!(
                                "lang={language_name}, lines={}/{total_lines}, colors={}, trunc={truncated}",
                                lines.len(),
                                colors.len()
                            ),
                        )
                    }
                    PreviewBody::Markdown { blocks, source_lines, truncated, total_lines } => (
                        "MARKDOWN",
                        format!(
                            "blocks={}, src_lines={}/{total_lines}, trunc={truncated}",
                            blocks.len(),
                            source_lines.len()
                        ),
                    ),
                    PreviewBody::Media {
                        kind,
                        format_label,
                        duration_us,
                        cover_art,
                        details,
                        ..
                    } => (
                        "MEDIA",
                        format!(
                            "kind={kind:?}, fmt={format_label}, dur_us={duration_us}, art={}, details={}",
                            cover_art.is_some(),
                            details.len()
                        ),
                    ),
                    PreviewBody::Folder { item_count, capped, total_bytes, .. } => (
                        "FOLDER",
                        format!("items={item_count}, capped={capped}, bytes={total_bytes}"),
                    ),
                    PreviewBody::Metadata { details, bfs_attrs } => (
                        "METADATA",
                        format!(
                            "mime={}, details={}, bfs_attrs={}",
                            doc.mime_type,
                            details.len(),
                            bfs_attrs.len()
                        ),
                    ),
                };
                println!("{kind:<9} | {:<18} | {detail} | {name}", doc.format_label);
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let mut headless_frames: Option<u32> = None;
    let mut locale_override: Option<String> = None;
    let mut initial_page: usize = 0;
    let mut inspect_mode = false;
    let mut positional_paths: Vec<PathBuf> = Vec::new();

    let mut i = 1;
    let mut end_of_opts = false;
    while i < args.len() {
        if end_of_opts {
            positional_paths.push(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        match args[i].to_str() {
            Some("--") => {
                end_of_opts = true;
                i += 1;
            }
            Some("-h" | "--help") => {
                print_help();
                return ExitCode::SUCCESS;
            }
            Some("--inspect") => {
                inspect_mode = true;
                i += 1;
            }
            Some("--headless-frames") if i + 1 < args.len() => {
                headless_frames = Some(
                    args[i + 1]
                        .to_str()
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(2),
                );
                i += 2;
            }
            Some("--locale") if i + 1 < args.len() => {
                if let Some(s) = args[i + 1].to_str() {
                    locale_override = Some(s.to_string());
                }
                i += 2;
            }
            Some("--page") if i + 1 < args.len() => {
                initial_page = args[i + 1]
                    .to_str()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1)
                    .saturating_sub(1);
                i += 2;
            }
            Some(other) if other.starts_with('-') => {
                i += 1;
            }
            _ => {
                positional_paths.push(PathBuf::from(&args[i]));
                i += 1;
            }
        }
    }

    if inspect_mode {
        run_inspect(&positional_paths);
        return ExitCode::SUCCESS;
    }

    let path = positional_paths
        .into_iter()
        .last()
        .unwrap_or_else(|| PathBuf::from("/boot/home"));

    let _headless_app = if headless_frames.is_some() {
        renku_window::App::init(APP_SIGNATURE).ok()
    } else {
        None
    };

    let platform = if let Some(frames) = headless_frames {
        RenkuPlatform::new_headless(frames)
    } else {
        match RenkuPlatform::new(APP_SIGNATURE) {
            Ok(plat) => plat,
            Err(err) => {
                eprintln!("[renku-quicklook] failed to initialize RenkuPlatform: {err}");
                return ExitCode::FAILURE;
            }
        }
    };

    let catalog = Catalog::load(locale_override.as_deref());
    let initial_title = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| catalog.tr("Quick Look").to_string());
    let theme = HaikuTheme::from_system();

    let auto_play_media = headless_frames.is_none();
    Application::with_platform(platform).run(move |cx| {
        let font_scale = media_ui::theme_font_scale(&theme);
        let display_size = cx.primary_display().map(|d| {
            let sz = d.bounds().size;
            (f32::from(sz.width), f32::from(sz.height))
        });
        let (win_w, win_h) = default_window_size(display_size, font_scale);
        let bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(initial_title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    QuickLookView::new(
                        path,
                        initial_page,
                        auto_play_media,
                        catalog,
                        theme,
                        window,
                        cx,
                    )
                })
            },
        )
        .detach();
    });
    renku_quicklook::media::shutdown_all_media();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::default_window_size;

    #[test]
    fn default_window_size_scales_for_hidpi_and_clamps_to_primary_display() {
        // 1920x1080 at 1x keeps classic 940x620 size.
        assert_eq!(default_window_size(Some((1920.0, 1080.0)), 1.0), (940.0, 620.0));
        // 2880x1800 Retina MacBookPro at 1.5x (18pt) and 2.0x (24pt) scales cleanly.
        assert_eq!(
            default_window_size(Some((2880.0, 1800.0)), 1.5),
            (1410.0, 930.0)
        );
        assert_eq!(
            default_window_size(Some((2880.0, 1800.0)), 2.0),
            (1880.0, 1240.0)
        );
        // 1024x768 screen at 1.5x clamps inside display margins without overflowing.
        assert_eq!(
            default_window_size(Some((1024.0, 768.0)), 1.5),
            (976.0, 672.0)
        );
        // 800x600 screen clamps cleanly even at 1.0x.
        assert_eq!(
            default_window_size(Some((800.0, 600.0)), 1.0),
            (752.0, 504.0)
        );
        // Missing display or NaN font scale falls back safely.
        assert_eq!(default_window_size(None, 1.5), (940.0, 620.0));
        assert_eq!(
            default_window_size(Some((1920.0, 1080.0)), f32::NAN),
            (940.0, 620.0)
        );
    }
}
