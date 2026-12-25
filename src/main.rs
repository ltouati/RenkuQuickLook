// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#![forbid(unsafe_code)]

//! RenkuOS Quick Look (`Space` Preview in Tracker) built on GPUI (`gpui.rs`)
//! and `renku-kit` (authentic Haiku Interface Kit widgets).

mod ui;

use crate::ui::QuickLookView;
use gpui::{AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_renku::RenkuPlatform;
use renku_kit::HaikuTheme;
use renku_quicklook::i18n::{APP_SIGNATURE, Catalog};
use std::path::PathBuf;

fn print_help() {
    println!("RenkuQuickLook — Space-bar file previewer for RenkuOS");
    println!();
    println!("Usage: renku-quicklook [options] <path>");
    println!("  --page <N>               Initial PDF page (1-indexed)");
    println!("  --locale <locale>        Override locale (e.g. fr_FR.UTF-8)");
    println!("  --headless-frames <N>    Render N frames headlessly for GPU verification");
    println!("  -h, --help               Show this help message");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut headless_frames: Option<u32> = None;
    let mut locale_override: Option<String> = None;
    let mut initial_page: usize = 0;
    let mut target_path: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--headless-frames" if i + 1 < args.len() => {
                headless_frames = Some(args[i + 1].parse::<u32>().unwrap_or(2));
                i += 2;
            }
            "--locale" if i + 1 < args.len() => {
                locale_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--page" if i + 1 < args.len() => {
                initial_page = args[i + 1].parse::<usize>().unwrap_or(1).saturating_sub(1);
                i += 2;
            }
            other if !other.starts_with('-') => {
                target_path = Some(PathBuf::from(other));
                i += 1;
            }
            _ => i += 1,
        }
    }

    let path = target_path.unwrap_or_else(|| PathBuf::from("/boot/home"));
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
        RenkuPlatform::new(APP_SIGNATURE).expect("failed to initialize RenkuPlatform")
    };

    let catalog = match locale_override {
        Some(loc) => Catalog::for_locale(&loc),
        None => Catalog::from_environment(),
    };
    let theme = HaikuTheme::from_system();

    Application::with_platform(platform).run(move |cx| {
        let bounds = Bounds::centered(None, size(px(780.0), px(480.0)), cx);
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
                cx.new(|cx| QuickLookView::new(path, initial_page, catalog, theme, window, cx))
            },
        )
        .detach();
    });
}
