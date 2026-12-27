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
    let initial_title = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Quick Look".to_string());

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

    let catalog = match locale_override {
        Some(loc) => Catalog::for_locale(&loc),
        None => Catalog::from_environment(),
    };
    let theme = HaikuTheme::from_system();

    let auto_play_media = headless_frames.is_none();
    Application::with_platform(platform).run(move |cx| {
        let bounds = Bounds::centered(None, size(px(940.0), px(620.0)), cx);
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
