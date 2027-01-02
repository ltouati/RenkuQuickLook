// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pixel-accurate RenkuOS Quick Look GPUI view built on `renku-kit`
//! (Haiku `BButton`, `BScrollBar`, `BBox`, `BSeparatorView`, `HaikuControlLook`,
//! live `B_COLORS_UPDATED` Light/Dark support, and live Tracker IPC polling).

use crate::media_ui::{
    render_audio_stage, render_transport_capsule, render_video_stage, render_volume_capsule,
    theme_font_scale, timeline_track_bounds, volume_track_bounds,
};
use gpui::{
    ClipboardItem, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render, RenderImage,
    ScrollDelta, ScrollEvent, Styled, Window, div, img, px, rgb,
};
use renku_kit::animation::{Animated, Edge, Motion, RenkuAnimateExt, Transition, ms};
use renku_kit::{
    B_DARKEN_2_TINT, B_DARKEN_3_TINT, ButtonStyle, HaikuTheme, IconCache, ScrollBarState,
    recessed_outer_frame, renku_button, renku_keycap, renku_separator, renku_vertical_scrollbar,
    tint_color,
};
use renku_quicklook::animated::frame_index_for_elapsed;
use renku_quicklook::bridge::{
    DecodedImage, SupportingApp, TrackerIpcEvent, TrackerIpcGuard, TrackerSelectionEchoFilter,
    copy_image_to_clipboard, list_supporting_apps, open_with_app, select_in_tracker,
    wait_for_tracker_ipc,
};
use renku_quicklook::embed::{
    EmbedRenderCtx, decoded_to_render_image, into_render_image, muted_panel_text,
    render_code_lines, render_compact_tool_button, render_down_chevron, render_folder_entries,
    render_icon_slot, render_loading_stage, render_markdown_document, render_metadata_view,
    render_pdf_fallback_sheet, render_table_document,
};
use renku_quicklook::format::{
    PanZoomState, SiblingList, format_iec_bytes, format_status_location, pdf_target_render_dim,
};
use renku_quicklook::i18n::Catalog;
use renku_quicklook::loader::{
    AsyncLoader, LOADING_REVEAL_DELAY, MAX_PREFETCH_BYTES, PrefetchCache, PrefetchKey,
    is_prefetch_eligible_path, should_reveal_loading_indicator,
};
use renku_quicklook::media::{
    MediaControlsState, MediaKind, MediaSession, SKIP_INTERVAL_US, scrub_fraction,
};
use renku_quicklook::nav_anim::{
    NavTransitionState, QUICKLOOK_APPEAR_MS, QUICKLOOK_APPEAR_OFFSET_Y, QUICKLOOK_COPIED_HUD_MS,
    QUICKLOOK_OPEN_WITH_MS, clamp_sampled_zoom,
};
use renku_quicklook::providers::{PreviewBody, PreviewDocument, PreviewOptions, QuickLookEngine};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

/// Single-source-of-truth HiDPI chrome dimensions for the Quick Look toolbar,
/// status bar, Open With popover offset, viewport height deduction, and compact
/// toolbar buttons across 1x (12pt), 1.5x (18pt), and 2x (24pt) font scales.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickLookChromeMetrics {
    pub font_scale: f32,
    pub toolbar_h: f32,
    pub status_h: f32,
    pub open_with_top: f32,
    pub viewport_deduction_h: f32,
    pub compact_btn_w: f32,
    pub zoom_btn_w: f32,
    pub chevron_btn_w: f32,
    pub open_with_min_w: f32,
    pub open_with_max_w: f32,
    pub toolbar_icon_px: f32,
}

impl QuickLookChromeMetrics {
    pub fn for_scale(font_scale: f32) -> Self {
        let scale = if font_scale.is_finite() {
            font_scale.max(1.0)
        } else {
            1.0
        };
        let toolbar_h = (52.0 * scale).round();
        let status_h = (30.0 * scale).round();
        let open_with_top = (48.0 * scale).round();
        let viewport_deduction_h = toolbar_h + status_h + 14.0;
        let compact_btn_w = (28.0 * scale).round();
        let zoom_btn_w = (50.0 * scale).round();
        let chevron_btn_w = (26.0 * scale).round();
        let open_with_min_w = (210.0 * scale).round();
        let open_with_max_w = (280.0 * scale).round();
        let toolbar_icon_px = (24.0 * scale).round();
        Self {
            font_scale: scale,
            toolbar_h,
            status_h,
            open_with_top,
            viewport_deduction_h,
            compact_btn_w,
            zoom_btn_w,
            chevron_btn_w,
            open_with_min_w,
            open_with_max_w,
            toolbar_icon_px,
        }
    }

    pub fn from_theme(theme: &HaikuTheme) -> Self {
        Self::for_scale(theme_font_scale(theme))
    }
}

/// Maximum GPU-resident `RenderImage` handles retained across page/file switches.
/// Kept <= 3 so it fits cleanly inside `RenkuAtlas`'s 4 polychrome pages with
/// 1 spare page for flicker-free transitions.
const MAX_RESIDENT_GPU_IMAGES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderImageCacheKey {
    path: PathBuf,
    size_bytes: u64,
    modified: Option<SystemTime>,
    page: usize,
    render_dim: u32,
}

impl RenderImageCacheKey {
    fn from_path(path: &Path, size_bytes: u64, page: usize, render_dim: u32) -> Self {
        let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        Self {
            path: path.to_path_buf(),
            size_bytes,
            modified,
            page,
            render_dim,
        }
    }
}

/// Bounded MRU cache for GPU-uploaded image handles (returns evicted LRU entry
/// so the caller can invoke `window.drop_image()` to reclaim atlas space).
struct BoundedImageCache<V: Clone> {
    capacity: usize,
    entries: VecDeque<(RenderImageCacheKey, V)>,
}

impl<V: Clone> BoundedImageCache<V> {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    fn get(&mut self, key: &RenderImageCacheKey) -> Option<V> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let (k, v) = self.entries.remove(pos)?;
        let out = v.clone();
        self.entries.push_front((k, v));
        Some(out)
    }

    fn insert(&mut self, key: RenderImageCacheKey, value: V) -> Option<V> {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key)
            && let Some((_, old)) = self.entries.remove(pos)
        {
            self.entries.push_front((key, value));
            return Some(old);
        }
        let evicted = if self.entries.len() >= self.capacity {
            self.entries.pop_back().map(|(_, v)| v)
        } else {
            None
        };
        self.entries.push_front((key, value));
        evicted
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Request continuous VSync animation frames only while actively playing
/// audio/video, stepping animated GIF/WebP frames, or displaying the loading
/// indicator; static previews render purely on demand at 0% idle CPU.
fn should_request_animation_frame(
    is_media: bool,
    is_playing: bool,
    is_animated: bool,
    show_loading: bool,
) -> bool {
    (is_media && is_playing) || is_animated || show_loading
}

struct PreviewLoadRequest {
    path: PathBuf,
    opts: PreviewOptions,
    prev_volume: f32,
    prev_muted: bool,
    is_prefetch: bool,
}

#[derive(Clone)]
struct CachedPreview {
    document: Arc<PreviewDocument>,
    predecoded_image: Option<Arc<RenderImage>>,
    page: usize,
    render_dim: u32,
}

struct PreviewLoadPayload {
    path: PathBuf,
    page: usize,
    dark_mode: bool,
    render_dim: u32,
    document: Option<PreviewDocument>,
    predecoded_image: Option<Arc<RenderImage>>,
    media_session: Option<MediaSession>,
    media_controls: Option<MediaControlsState>,
    media_video_frame: Option<(Arc<RenderImage>, u32, u32)>,
    media_cover_art: Option<Arc<RenderImage>>,
}

struct LoadingState {
    generation: u64,
    path: PathBuf,
    page: usize,
    size_label: Option<String>,
    started_at: Instant,
    reveal_indicator: bool,
}

impl LoadingState {
    fn is_indicator_visible(&self, has_existing_doc: bool) -> bool {
        self.reveal_indicator
            || should_reveal_loading_indicator(self.started_at.elapsed(), has_existing_doc)
    }

    fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }
}

/// Runs the full preview decode (file inspection, image/HEIC/RAW/PDF rasterization,
/// BGRA `RenderImage` conversion, and Media Kit session open) on the caller thread
/// (background worker in interactive mode, or main thread in headless verification).
fn execute_preview_load(
    engine: &mut QuickLookEngine,
    req: PreviewLoadRequest,
    cancel: &AtomicBool,
) -> PreviewLoadPayload {
    let render_dim = req.opts.render_max_dim.unwrap_or(0);
    let dark_mode = req.opts.dark_mode;
    let mut doc = engine.load_preview_with_options(&req.path, req.opts, cancel);
    if cancel.load(Ordering::Acquire) {
        return PreviewLoadPayload {
            path: req.path,
            page: req.opts.page,
            dark_mode,
            render_dim,
            document: None,
            predecoded_image: None,
            media_session: None,
            media_controls: None,
            media_video_frame: None,
            media_cover_art: None,
        };
    }

    let predecoded_image = doc.as_ref().and_then(|d| {
        let decoded: &DecodedImage = match &d.body {
            PreviewBody::Image { image, .. } => image.as_ref(),
            PreviewBody::AnimatedImage { frames, .. } => frames.first()?.as_ref(),
            PreviewBody::Svg { image, .. } => image.as_ref(),
            PreviewBody::Font { specimen, .. } => specimen.as_ref(),
            PreviewBody::Pdf {
                rendered: Some(img),
                ..
            } => img.as_ref(),
            _ => return None,
        };
        decoded_to_render_image(decoded)
    });

    if cancel.load(Ordering::Acquire) {
        return PreviewLoadPayload {
            path: req.path,
            page: req.opts.page,
            dark_mode,
            render_dim,
            document: None,
            predecoded_image: None,
            media_session: None,
            media_controls: None,
            media_video_frame: None,
            media_cover_art: None,
        };
    }

    let mut media_session = None;
    let mut media_controls = None;
    let mut media_video_frame = None;
    let mut media_cover_art = None;

    // Never open Media Kit sessions or touch audio hardware during background prefetch.
    if !req.is_prefetch
        && let Some(PreviewDocument {
            body:
                PreviewBody::Media {
                    kind,
                    duration_us,
                    codec_summary,
                    title,
                    artist,
                    cover_art,
                    ..
                },
            kind_key,
            ..
        }) = doc.as_mut()
    {
        let mut controls = MediaControlsState::new(*duration_us);
        controls.volume = req.prev_volume;
        controls.muted = req.prev_muted;

        if !cancel.load(Ordering::Acquire)
            && let Some(mut session) = MediaSession::open(&req.path)
        {
            if cancel.load(Ordering::Acquire) {
                drop(session);
                return PreviewLoadPayload {
                    path: req.path,
                    page: req.opts.page,
                    dark_mode,
                    render_dim,
                    document: None,
                    predecoded_image: None,
                    media_session: None,
                    media_controls: None,
                    media_video_frame: None,
                    media_cover_art: None,
                };
            }
            let fallback_is_video = *kind == MediaKind::Video;
            *kind = session.info.kind(fallback_is_video);
            *kind_key = match *kind {
                MediaKind::Video => "Video",
                MediaKind::Audio => "Audio",
            };
            if session.info.duration_us > 0 {
                *duration_us = session.info.duration_us;
                controls.duration_us = session.info.duration_us;
            }
            if !session.info.codec_summary.is_empty() {
                *codec_summary = session.info.codec_summary.clone();
            }
            if session.info.title.is_some() {
                *title = session.info.title.clone();
            }
            if session.info.artist.is_some() {
                *artist = session.info.artist.clone();
            }
            if cover_art.is_none()
                && *kind == MediaKind::Audio
                && let Some(native_art) = session.copy_embedded_artwork()
            {
                *cover_art = Some(native_art);
            }
            if let Some(frame0) = session.take_new_video_frame()
                && let Some(handle) = decoded_to_render_image(&frame0)
            {
                media_video_frame = Some((handle, frame0.width, frame0.height));
            }
            session.set_volume(controls.effective_volume());
            session.set_rate(controls.speed_rate());
            media_session = Some(session);
        }

        if let Some(art) = cover_art.as_ref() {
            media_cover_art = decoded_to_render_image(art);
        }
        media_controls = Some(controls);
    }

    PreviewLoadPayload {
        path: req.path,
        page: req.opts.page,
        dark_mode,
        render_dim,
        document: doc,
        predecoded_image,
        media_session,
        media_controls,
        media_video_frame,
        media_cover_art,
    }
}

enum PreviewRunner {
    Sync(Box<QuickLookEngine>),
    Async(AsyncLoader<PreviewLoadRequest, PreviewLoadPayload>),
}

impl PreviewRunner {
    fn is_async(&self) -> bool {
        matches!(self, Self::Async(_))
    }

    fn active_generation(&self) -> u64 {
        match self {
            Self::Async(loader) => loader.active_generation(),
            Self::Sync(_) => 0,
        }
    }

    fn cancel_current(&mut self) {
        if let Self::Async(loader) = self {
            loader.cancel_current();
        }
    }
}

pub struct QuickLookView {
    runner: PreviewRunner,
    loading: Option<LoadingState>,
    catalog: Catalog,
    theme: HaikuTheme,
    icons: IconCache,
    siblings: SiblingList,
    document: Option<Arc<PreviewDocument>>,
    rendered_image: Option<Arc<RenderImage>>,
    image_cache: BoundedImageCache<Arc<RenderImage>>,
    prefetch_cache: PrefetchCache<CachedPreview>,
    stale_images: Vec<Arc<RenderImage>>,
    pan_zoom: PanZoomState,
    animated_zoom: Animated<f32>,
    sampled_zoom: f32,
    nav_anim: NavTransitionState,
    animate_ui: bool,
    pdf_rendered_dim: u32,
    pdf_page: usize,
    copied_until: Option<Instant>,
    open_with_open: bool,
    supporting_apps: Vec<SupportingApp>,
    scrollbar: ScrollBarState,
    last_track_travel: f32,
    focus_handle: FocusHandle,
    _ipc_task: Option<gpui::Task<()>>,
    ipc_thread: Option<std::thread::JoinHandle<()>>,
    ipc: TrackerIpcGuard,
    echo_filter: TrackerSelectionEchoFilter,
    applied_title: String,
    show_source: bool,
    anim_started_at: Instant,
    anim_frame_idx: usize,
    anim_frame_cache: Vec<Option<Arc<RenderImage>>>,
    auto_play_media: bool,
    media_session: Option<MediaSession>,
    media_controls: MediaControlsState,
    media_video_frame: Option<(Arc<RenderImage>, u32, u32)>,
    media_cover_art: Option<Arc<RenderImage>>,
    media_scrub_bounds: (f32, f32),
    media_volume_bounds: (f32, f32),
    #[cfg(test)]
    quit_requests: usize,
}

impl Drop for QuickLookView {
    fn drop(&mut self) {
        // Drop `_ipc_task` (closing receiver), remove native IPC semaphore so
        // `wait_for_tracker_ipc` unblocks immediately, then join the helper thread.
        self._ipc_task.take();
        self.ipc.remove_now();
        if let Some(handle) = self.ipc_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Validates that `path` is a real local filesystem path before handing it to
/// `/bin/open`, preventing URL/MIME argument confusion.
fn spawn_system_open_local_path(path: &Path) {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(c) = std::fs::canonicalize(path) {
        c
    } else {
        return;
    };
    if !abs.exists() {
        return;
    }
    let _ = Command::new("/bin/open").arg(&abs).spawn();
}

impl QuickLookView {
    pub fn new(
        initial_path: PathBuf,
        initial_page: usize,
        auto_play_media: bool,
        catalog: Catalog,
        theme: HaikuTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_appearance(window, |this, _win, cx| {
            let was_dark = this.theme.is_dark();
            this.theme = HaikuTheme::from_system();
            if this.theme.is_dark() != was_dark
                && matches!(
                    this.document.as_ref().map(|d| &d.body),
                    Some(
                        PreviewBody::Text { .. }
                            | PreviewBody::Markdown { .. }
                            | PreviewBody::Svg { .. }
                            | PreviewBody::Font { .. }
                            | PreviewBody::Table { .. }
                    )
                )
            {
                let cur = this.siblings.current_path().to_path_buf();
                this.start_load(&cur, this.pdf_page, cx);
            }
            cx.notify();
        })
        .detach();

        let siblings = SiblingList::from_path(&initial_path);
        let mut engine = QuickLookEngine::default_renku();
        let runner = if auto_play_media {
            let (loader, load_rx) =
                AsyncLoader::new(move |req: PreviewLoadRequest, cancel: &AtomicBool| {
                    execute_preview_load(&mut engine, req, cancel)
                });

            // Receive completed background decodes on the GPUI foreground task:
            // - Idle prefetches populate `prefetch_cache` silently (0 UI redraws).
            // - Foreground loads flip seamlessly into the viewport and trigger idle prefetch.
            cx.spawn(async move |this, cx| {
                while let Ok(output) = load_rx.recv().await {
                    let alive = this
                        .update(cx, |view, cx| {
                            if output.is_prefetch {
                                view.store_prefetch_payload(output.payload);
                            } else if view.runner.active_generation() == output.generation {
                                view.apply_load_payload(output.payload);
                                view.schedule_idle_prefetch();
                                cx.notify();
                            }
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            })
            .detach();
            PreviewRunner::Async(loader)
        } else {
            PreviewRunner::Sync(Box::new(engine))
        };

        let ipc = TrackerIpcGuard::install();

        // Event-driven Tracker IPC wakeup thread (0% CPU when idle; wakes GPUI
        // immediately whenever Tracker sends 'qltg', 'qlup', or B_REFS_RECEIVED).
        // Dropping `_ipc_task` when `QuickLookView` drops closes `rx`, causing
        // `tx.is_closed()` to immediately exit the wakeup thread (no `Arc<AtomicBool>`).
        let (_ipc_task, ipc_thread) = if cfg!(target_os = "haiku") && auto_play_media {
            let (tx, rx) = async_channel::bounded::<()>(1);
            let handle = std::thread::Builder::new()
                .name("ql-ipc-wait".into())
                .spawn(move || {
                    while !tx.is_closed() {
                        let woke = wait_for_tracker_ipc(250);
                        if woke < 0 {
                            break;
                        }
                        if woke > 0 {
                            let _ = tx.try_send(());
                        }
                    }
                })
                .ok();
            let task = cx.spawn(async move |this, cx| {
                while rx.recv().await.is_ok() {
                    let alive = this
                        .update(cx, |view, cx| {
                            view.poll_tracker_ipc(cx);
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            });
            (Some(task), handle)
        } else {
            (None, None)
        };

        let mut view = Self {
            runner,
            loading: None,
            catalog,
            theme,
            icons: IconCache::new(),
            siblings,
            document: None,
            rendered_image: None,
            image_cache: BoundedImageCache::new(MAX_RESIDENT_GPU_IMAGES),
            prefetch_cache: PrefetchCache::new(MAX_PREFETCH_BYTES),
            stale_images: Vec::new(),
            pan_zoom: PanZoomState::new(),
            animated_zoom: Animated::new(100.0),
            sampled_zoom: 100.0,
            nav_anim: NavTransitionState::new(),
            animate_ui: auto_play_media,
            pdf_rendered_dim: pdf_target_render_dim(100),
            pdf_page: initial_page,
            copied_until: None,
            open_with_open: false,
            supporting_apps: Vec::new(),
            scrollbar: ScrollBarState::new(),
            last_track_travel: 240.0,
            focus_handle: cx.focus_handle(),
            _ipc_task,
            ipc_thread,
            ipc,
            echo_filter: TrackerSelectionEchoFilter::default(),
            applied_title: String::new(),
            show_source: false,
            anim_started_at: Instant::now(),
            anim_frame_idx: 0,
            anim_frame_cache: Vec::new(),
            auto_play_media,
            media_session: None,
            media_controls: MediaControlsState::new(0),
            media_video_frame: None,
            media_cover_art: None,
            media_scrub_bounds: (200.0, 400.0),
            media_volume_bounds: (640.0, 108.0),
            #[cfg(test)]
            quit_requests: 0,
        };
        let target = view.siblings.current_path().to_path_buf();
        view.start_load(&target, initial_page, cx);
        view
    }

    fn start_load(&mut self, path: &Path, page: usize, cx: &mut Context<Self>) {
        // Stop any active audio/video session immediately so sound ceases before
        // the next file finishes decoding.
        self.media_session = None;
        self.open_with_open = false;
        self.pdf_page = page;
        self.scrollbar.offset = 0;
        self.show_source = false;

        let target_dim = pdf_target_render_dim(self.pan_zoom.zoom_percent);
        let dark_mode = self.theme.is_dark();

        // Fast path: promote already-prefetched static preview synchronously (< 1 ms,
        // zero loading flash, zero worker round-trip).
        if let Some(key) = PrefetchKey::from_path(path, page, dark_mode, target_dim)
            && let Some(cached) = self.prefetch_cache.get(&key)
        {
            self.runner.cancel_current();
            self.apply_cached_preview(cached);
            self.schedule_idle_prefetch();
            return;
        }

        let req = PreviewLoadRequest {
            path: path.to_path_buf(),
            opts: PreviewOptions {
                page,
                dark_mode,
                render_max_dim: Some(target_dim),
            },
            prev_volume: self.media_controls.volume,
            prev_muted: self.media_controls.muted,
            is_prefetch: false,
        };

        let req_gen = match &mut self.runner {
            PreviewRunner::Sync(engine) => {
                let cancel = AtomicBool::new(false);
                let payload = execute_preview_load(engine, req, &cancel);
                self.apply_load_payload(payload);
                return;
            }
            PreviewRunner::Async(loader) => loader.submit(req),
        };
        let size_label = std::fs::metadata(path)
            .ok()
            .filter(|m| !m.is_dir())
            .map(|m| format_iec_bytes(m.len()));
        self.loading = Some(LoadingState {
            generation: req_gen,
            path: path.to_path_buf(),
            page,
            size_label,
            started_at: Instant::now(),
            reveal_indicator: self.document.is_none(),
        });

        // Reveal the animated loading stage once decoding exceeds the 60 ms
        // anti-flicker grace delay so fast files never flash a spinner.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LOADING_REVEAL_DELAY).await;
            let _ = this.update(cx, |view, cx| {
                if let Some(ref mut loading) = view.loading
                    && loading.generation == req_gen
                {
                    loading.reveal_indicator = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn store_prefetch_payload(&mut self, payload: PreviewLoadPayload) {
        let Some(doc) = payload.document else {
            return;
        };
        if doc.is_media() {
            return;
        }
        let doc_arc = Arc::new(doc);
        let effective_page = match &doc_arc.body {
            PreviewBody::Pdf { page, .. } => *page,
            _ => payload.page,
        };
        let cache_dim = if payload.render_dim > 0 {
            payload.render_dim
        } else {
            pdf_target_render_dim(100)
        };
        if let Some(key) = PrefetchKey::from_path(
            &doc_arc.path,
            effective_page,
            payload.dark_mode,
            cache_dim,
        ) {
            let base_mem = doc_arc.estimated_memory_bytes();
            let mem = if payload.predecoded_image.is_some() {
                base_mem.saturating_mul(2)
            } else {
                base_mem
            };
            self.prefetch_cache.insert(
                key,
                CachedPreview {
                    document: doc_arc,
                    predecoded_image: payload.predecoded_image,
                    page: effective_page,
                    render_dim: cache_dim,
                },
                mem,
            );
        }
    }

    fn promote_rendered_image(
        &mut self,
        d: &PreviewDocument,
        predecoded: Option<&Arc<RenderImage>>,
        pdf_cache_dim: u32,
    ) -> Option<Arc<RenderImage>> {
        if let PreviewBody::AnimatedImage { frames, .. } = &d.body {
            // Animated frames are NOT placed in the persistent 3-slot GPU cache
            // so cycling frames reclaims the atlas slot on every step.
            return predecoded
                .cloned()
                .or_else(|| frames.first().and_then(|f| decoded_to_render_image(f)));
        }
        let (decoded, cache_page, cache_dim): (&DecodedImage, usize, u32) = match &d.body {
            PreviewBody::Image { image, .. } => (image.as_ref(), 0, 0),
            PreviewBody::Svg { image, .. } => (image.as_ref(), 0, 0),
            PreviewBody::Font { specimen, .. } => {
                (specimen.as_ref(), usize::from(self.theme.is_dark()), 0)
            }
            PreviewBody::Pdf {
                page: clamped_page,
                rendered: Some(img),
                ..
            } => (img.as_ref(), *clamped_page, pdf_cache_dim),
            _ => return None,
        };
        let key = RenderImageCacheKey::from_path(&d.path, d.size_bytes, cache_page, cache_dim);
        if let Some(cached) = self.image_cache.get(&key) {
            return Some(cached);
        }
        let handle = predecoded
            .cloned()
            .or_else(|| decoded_to_render_image(decoded))?;
        if let Some(evicted) = self.image_cache.insert(key, Arc::clone(&handle)) {
            self.stale_images.push(evicted);
        }
        Some(handle)
    }

    fn apply_cached_preview(&mut self, cached: CachedPreview) {
        self.loading = None;
        self.media_session = None;
        if let Some((old_frame, _, _)) = self.media_video_frame.take() {
            self.stale_images.push(old_frame);
        }
        if let Some(old_art) = self.media_cover_art.take() {
            self.stale_images.push(old_art);
        }
        self.anim_started_at = Instant::now();
        self.anim_frame_idx = 0;
        for cached_frame in self.anim_frame_cache.drain(..).flatten() {
            self.stale_images.push(cached_frame);
        }
        if self.document.as_deref().is_some_and(PreviewDocument::is_animated)
            && let Some(old_anim) = self.rendered_image.take()
        {
            self.stale_images.push(old_anim);
        }

        self.rendered_image = self.promote_rendered_image(
            &cached.document,
            cached.predecoded_image.as_ref(),
            cached.render_dim,
        );
        if let PreviewBody::Pdf { page, .. } = &cached.document.body {
            self.pdf_page = *page;
            self.pdf_rendered_dim = cached.render_dim;
        } else {
            self.pdf_page = cached.page;
            self.pdf_rendered_dim = pdf_target_render_dim(100);
        }
        self.document = Some(cached.document);
        self.nav_anim.commit_pending();
    }

    fn enqueue_prefetch(&mut self, path: &Path, page: usize, render_dim: u32) {
        if !self.runner.is_async() || !is_prefetch_eligible_path(path) {
            return;
        }
        let dark_mode = self.theme.is_dark();
        let Some(key) = PrefetchKey::from_path(path, page, dark_mode, render_dim) else {
            return;
        };
        if self.prefetch_cache.contains(&key) {
            return;
        }
        if let PreviewRunner::Async(loader) = &mut self.runner {
            loader.submit_prefetch(PreviewLoadRequest {
                path: path.to_path_buf(),
                opts: PreviewOptions {
                    page,
                    dark_mode,
                    render_max_dim: Some(render_dim),
                },
                prev_volume: self.media_controls.volume,
                prev_muted: self.media_controls.muted,
                is_prefetch: true,
            });
        }
    }

    /// Silently queues idle prefetching for the next/previous PDF pages and
    /// adjacent static sibling files (never touching live audio/video sessions).
    fn schedule_idle_prefetch(&mut self) {
        if !self.runner.is_async() {
            return;
        }
        // 1. Multi-page PDF: prioritize page + 1, then page - 1 at current zoom tier.
        let pdf_neighbors = self.document.as_deref().and_then(|doc| match &doc.body {
            PreviewBody::Pdf {
                page, total_pages, ..
            } if *total_pages > 1 => Some((doc.path.clone(), *page, *total_pages)),
            _ => None,
        });
        if let Some((pdf_path, page, total_pages)) = pdf_neighbors {
            let dim = pdf_target_render_dim(self.pan_zoom.zoom_percent);
            if page + 1 < total_pages {
                self.enqueue_prefetch(&pdf_path, page + 1, dim);
            }
            if page > 0 {
                self.enqueue_prefetch(&pdf_path, page - 1, dim);
            }
        }
        // 2. Adjacent static siblings (+1 then -1) at default resolution.
        let default_dim = pdf_target_render_dim(100);
        if let Some(next) = self.siblings.peek_offset(1).map(Path::to_path_buf) {
            self.enqueue_prefetch(&next, 0, default_dim);
        }
        if let Some(prev) = self.siblings.peek_offset(-1).map(Path::to_path_buf) {
            self.enqueue_prefetch(&prev, 0, default_dim);
        }
    }

    /// Re-rasterizes the current PDF page at a sharper resolution tier after
    /// zooming in/out, keeping the existing page visible with zero flicker.
    fn reload_pdf_for_zoom(&mut self, target_dim: u32) {
        if !self.is_pdf_document() || target_dim == self.pdf_rendered_dim {
            return;
        }
        let path = self.siblings.current_path().to_path_buf();
        let dark_mode = self.theme.is_dark();
        if let Some(key) = PrefetchKey::from_path(&path, self.pdf_page, dark_mode, target_dim)
            && let Some(cached) = self.prefetch_cache.get(&key)
        {
            self.apply_cached_preview(cached);
            return;
        }
        let req = PreviewLoadRequest {
            path,
            opts: PreviewOptions {
                page: self.pdf_page,
                dark_mode,
                render_max_dim: Some(target_dim),
            },
            prev_volume: self.media_controls.volume,
            prev_muted: self.media_controls.muted,
            is_prefetch: false,
        };
        match &mut self.runner {
            PreviewRunner::Sync(engine) => {
                let cancel = AtomicBool::new(false);
                let payload = execute_preview_load(engine, req, &cancel);
                self.apply_load_payload(payload);
            }
            PreviewRunner::Async(loader) => {
                let _ = loader.submit(req);
            }
        }
    }

    fn sync_animated_zoom(&mut self) {
        let target = self.pan_zoom.zoom_percent as f32;
        if self.animate_ui {
            self.animated_zoom.animate_to(target, Motion::snappy());
        } else {
            self.animated_zoom.snap_to(target);
            self.sampled_zoom = target;
        }
    }

    fn snap_zoom_reset(&mut self) {
        self.pan_zoom.reset();
        self.animated_zoom.snap_to(100.0);
        self.sampled_zoom = 100.0;
    }

    fn apply_zoom_step(&mut self, delta_steps: i32) {
        let next = self.pan_zoom.step_zoom(delta_steps);
        self.sync_animated_zoom();
        if self.is_pdf_document() {
            let target_dim = pdf_target_render_dim(next);
            self.reload_pdf_for_zoom(target_dim);
        }
    }

    fn reset_zoom(&mut self) {
        self.pan_zoom.reset();
        self.sync_animated_zoom();
        if self.is_pdf_document() {
            let target_dim = pdf_target_render_dim(100);
            self.reload_pdf_for_zoom(target_dim);
        }
    }

    fn is_zoomable_active(&self) -> bool {
        self.loading.is_none()
            && !self.show_source
            && self
                .document
                .as_deref()
                .is_some_and(PreviewDocument::is_image_or_pdf)
    }

    fn is_copied_active(&self) -> bool {
        self.copied_until.is_some_and(|t| Instant::now() < t)
    }

    fn copy_current(&mut self, cx: &mut Context<Self>) {
        self.open_with_open = false;
        let mut copied = false;
        if let Some(doc) = self.document.as_deref() {
            if !self.show_source
                && let Some(img) = doc.copyable_image(self.anim_frame_idx)
            {
                copied = copy_image_to_clipboard(img);
            }
            if !copied {
                let text = doc.copyable_text(self.show_source);
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                copied = true;
            }
        } else {
            let path_str = self.siblings.current_path().display().to_string();
            cx.write_to_clipboard(ClipboardItem::new_string(path_str));
            copied = true;
        }
        if copied {
            let deadline = Instant::now() + std::time::Duration::from_millis(1600);
            self.copied_until = Some(deadline);
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1650))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.copied_until == Some(deadline) {
                        view.copied_until = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn toggle_open_with_menu(&mut self) {
        if self.open_with_open {
            self.open_with_open = false;
        } else {
            self.supporting_apps = list_supporting_apps(self.siblings.current_path());
            self.open_with_open = true;
        }
    }

    fn open_with_selected(&mut self, app_sig: &str, cx: &mut Context<Self>) {
        self.open_with_open = false;
        self.runner.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        let path = self.siblings.current_path();
        if !open_with_app(app_sig, path) {
            spawn_system_open_local_path(path);
        }
        cx.quit();
    }

    fn apply_load_payload(&mut self, payload: PreviewLoadPayload) {
        self.loading = None;
        self.media_session = None;
        if let Some((old_frame, _, _)) = self.media_video_frame.take() {
            self.stale_images.push(old_frame);
        }
        if let Some(old_art) = self.media_cover_art.take() {
            self.stale_images.push(old_art);
        }

        let doc = payload.document;
        self.anim_started_at = Instant::now();
        self.anim_frame_idx = 0;
        for cached_frame in self.anim_frame_cache.drain(..).flatten() {
            self.stale_images.push(cached_frame);
        }
        // Release any uncached active animated frame handle before replacing.
        if self.document.as_deref().is_some_and(PreviewDocument::is_animated)
            && let Some(old_anim) = self.rendered_image.take()
        {
            self.stale_images.push(old_anim);
        }
        let pdf_cache_dim = if payload.render_dim > 0 {
            payload.render_dim
        } else {
            pdf_target_render_dim(100)
        };
        self.rendered_image = doc.as_ref().and_then(|d| {
            self.promote_rendered_image(d, payload.predecoded_image.as_ref(), pdf_cache_dim)
        });

        if let Some(ref d) = doc
            && let PreviewBody::Pdf { page, .. } = &d.body
        {
            self.pdf_page = *page;
            self.pdf_rendered_dim = if payload.render_dim > 0 {
                payload.render_dim
            } else {
                pdf_target_render_dim(100)
            };
        } else {
            self.pdf_page = payload.page;
            self.pdf_rendered_dim = pdf_target_render_dim(100);
        }

        if let Some(mut controls) = payload.media_controls {
            if let Some(session) = payload.media_session {
                if self.auto_play_media {
                    session.set_playing(true);
                    controls.playing = true;
                }
                self.media_session = Some(session);
            }
            self.media_video_frame = payload.media_video_frame;
            self.media_cover_art = payload.media_cover_art;
            self.media_controls = controls;
        }
        let _ = payload.path;
        let doc_arc = doc.map(Arc::new);
        if let Some(ref d) = doc_arc
            && !d.is_media()
        {
            let cache_dim = if payload.render_dim > 0 {
                payload.render_dim
            } else {
                pdf_target_render_dim(100)
            };
            if let Some(key) =
                PrefetchKey::from_path(&d.path, self.pdf_page, payload.dark_mode, cache_dim)
            {
                let base_mem = d.estimated_memory_bytes();
                let mem = if payload.predecoded_image.is_some() {
                    base_mem.saturating_mul(2)
                } else {
                    base_mem
                };
                self.prefetch_cache.insert(
                    key,
                    CachedPreview {
                        document: Arc::clone(d),
                        predecoded_image: payload.predecoded_image,
                        page: self.pdf_page,
                        render_dim: cache_dim,
                    },
                    mem,
                );
            }
        }
        self.document = doc_arc;
        if self.document.is_some() {
            self.nav_anim.commit_pending();
        }
    }

    fn advance_animated_image(&mut self) {
        let Some(doc) = self.document.as_deref() else {
            return;
        };
        let PreviewBody::AnimatedImage { frames, delays_ms, .. } = &doc.body else {
            return;
        };
        if frames.len() <= 1 {
            return;
        }
        let elapsed_ms = self.anim_started_at.elapsed().as_millis() as u64;
        let next_idx = frame_index_for_elapsed(delays_ms, elapsed_ms).min(frames.len() - 1);
        if next_idx != self.anim_frame_idx {
            // Cache small animations (<= 24 frames & <= 256x256) to avoid
            // re-uploading & re-cloning on every loop cycle; larger frames swap
            // through `stale_images` so GPU atlas stays bounded.
            let cacheable = frames.len() <= 24
                && frames[0].width <= 256
                && frames[0].height <= 256;
            if cacheable {
                if self.anim_frame_cache.len() < frames.len() {
                    self.anim_frame_cache.resize(frames.len(), None);
                }
                // Preserve initial frame 0's GPU handle in the cache before
                // swapping away so it is reused on loop-around and properly
                // dropped through `stale_images` on document switch (QL-M3).
                if self.anim_frame_idx < self.anim_frame_cache.len()
                    && self.anim_frame_cache[self.anim_frame_idx].is_none()
                    && let Some(ref cur) = self.rendered_image
                {
                    self.anim_frame_cache[self.anim_frame_idx] = Some(Arc::clone(cur));
                }
                let next_handle = match self.anim_frame_cache[next_idx].as_ref() {
                    Some(cached) => Some(Arc::clone(cached)),
                    None => {
                        let built = decoded_to_render_image(&frames[next_idx]);
                        if let Some(ref h) = built {
                            self.anim_frame_cache[next_idx] = Some(Arc::clone(h));
                        }
                        built
                    }
                };
                if let Some(handle) = next_handle {
                    self.rendered_image = Some(handle);
                    self.anim_frame_idx = next_idx;
                }
            } else if let Some(next_handle) = decoded_to_render_image(&frames[next_idx]) {
                if let Some(prev) = self.rendered_image.replace(next_handle) {
                    self.stale_images.push(prev);
                }
                self.anim_frame_idx = next_idx;
            }
        }
    }

    fn poll_media_playback(&mut self) {
        let Some(session) = self.media_session.as_mut() else {
            return;
        };
        let snap = session.poll_state();
        if snap.duration_us > 0 {
            self.media_controls.duration_us = snap.duration_us;
        }
        if !self.media_controls.scrubbing_timeline {
            self.media_controls.position_us = snap.position_us;
        }
        self.media_controls.playing = snap.playing;
        self.media_controls.finished = snap.finished;

        if let Some(frame) = session.take_new_video_frame() {
            let (w, h) = (frame.width, frame.height);
            if let Some(handle) = into_render_image(frame)
                && let Some((old, _, _)) = self.media_video_frame.replace((handle, w, h))
            {
                self.stale_images.push(old);
            }
        }
    }

    fn toggle_media_play(&mut self) {
        if let Some(ref session) = self.media_session {
            let next = !self.media_controls.playing;
            session.set_playing(next);
            self.media_controls.playing = next;
            if next {
                self.media_controls.finished = false;
            }
        }
    }

    fn skip_media_by(&mut self, delta_us: i64) {
        let target = self
            .media_controls
            .skip_target_us(self.media_controls.position_us, delta_us);
        self.seek_media_to(target);
    }

    fn seek_media_to(&mut self, target_us: i64) {
        let clamped = target_us.clamp(0, self.media_controls.duration_us.max(0));
        self.media_controls.position_us = clamped;
        self.media_controls.finished = false;
        if let Some(ref session) = self.media_session {
            session.seek_us(clamped);
        }
    }

    fn apply_media_volume(&mut self, volume: f32) {
        self.media_controls.set_volume(volume);
        let eff = self.media_controls.effective_volume();
        if let Some(ref session) = self.media_session {
            session.set_volume(eff);
        }
    }

    fn toggle_media_mute(&mut self) {
        let eff = self.media_controls.toggle_mute();
        if let Some(ref session) = self.media_session {
            session.set_volume(eff);
        }
    }

    fn cycle_media_speed(&mut self) {
        let rate = self.media_controls.cycle_speed();
        if let Some(ref session) = self.media_session {
            session.set_rate(rate);
        }
    }

    fn is_media_document(&self) -> bool {
        self.document.as_deref().is_some_and(PreviewDocument::is_media)
    }

    fn current_window_title(&self) -> String {
        if let Some(ref loading) = self.loading {
            return loading.file_name();
        }
        if let Some(ref d) = self.document {
            return d.file_name.clone();
        }
        self.siblings
            .current_path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.catalog.tr("Quick Look").to_string())
    }

    fn sync_window_title(&mut self, window: &mut Window) {
        let title = self.current_window_title();
        if title != self.applied_title {
            window.set_window_title(&title);
            self.applied_title = title;
        }
    }

    fn step_sibling(&mut self, delta: isize, cx: &mut Context<Self>) {
        let prev = self.siblings.current_path().to_path_buf();
        let next = self.siblings.step(delta).to_path_buf();
        if next != prev {
            self.nav_anim.stage_step(delta);
        }
        self.snap_zoom_reset();
        self.start_load(&next, 0, cx);
        self.echo_filter.record(&next);
        let _ = select_in_tracker(&next);
    }

    fn step_pdf_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(doc) = self.document.as_deref() else {
            return;
        };
        let PreviewBody::Pdf { total_pages, .. } = &doc.body else {
            return;
        };
        if *total_pages <= 1 {
            return;
        }
        // Step from `self.pdf_page` rather than the previously rendered page so
        // rapid Left/Right presses skip intermediate pages while decoding.
        let next = (self.pdf_page as isize + delta).clamp(0, (*total_pages - 1) as isize) as usize;
        if next != self.pdf_page {
            self.nav_anim.stage_jump(self.pdf_page, next);
            self.pan_zoom.reset_pan();
            let cur = self.siblings.current_path().to_path_buf();
            self.start_load(&cur, next, cx);
        }
    }

    fn jump_pdf_page(&mut self, target_page: usize, cx: &mut Context<Self>) {
        let Some(doc) = self.document.as_deref() else {
            return;
        };
        let PreviewBody::Pdf { total_pages, .. } = &doc.body else {
            return;
        };
        if *total_pages <= 1 {
            return;
        }
        let next = target_page.min(total_pages - 1);
        if next != self.pdf_page {
            self.nav_anim.stage_jump(self.pdf_page, next);
            self.pan_zoom.reset_pan();
            let cur = self.siblings.current_path().to_path_buf();
            self.start_load(&cur, next, cx);
        }
    }

    fn is_pdf_document(&self) -> bool {
        matches!(
            self.document.as_ref().map(|d| &d.body),
            Some(PreviewBody::Pdf { .. })
        )
    }

    fn quit_cleanly(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.quit_requests += 1;
        }
        self.runner.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        cx.quit();
    }

    fn open_current(&mut self, cx: &mut Context<Self>) {
        // Cancel pending decode and stop inline media playback before handing off.
        #[cfg(test)]
        {
            self.quit_requests += 1;
        }
        self.open_with_open = false;
        self.runner.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        let path = self.siblings.current_path();
        spawn_system_open_local_path(path);
        cx.quit();
    }

    fn poll_tracker_ipc(&mut self, cx: &mut Context<Self>) {
        while let Some(ev) = self.ipc.poll() {
            match ev {
                TrackerIpcEvent::Toggle(None) => {
                    self.quit_cleanly(cx);
                    return;
                }
                TrackerIpcEvent::Toggle(Some(p)) => {
                    if p == self.siblings.current_path() {
                        self.quit_cleanly(cx);
                        return;
                    }
                    self.siblings = SiblingList::from_path(&p);
                    self.nav_anim.stage_step(1);
                    self.snap_zoom_reset();
                    self.start_load(&p, 0, cx);
                    cx.notify();
                }
                TrackerIpcEvent::UpdateSelection(p) => {
                    if self.echo_filter.consume_if_echo(&p) {
                        continue;
                    }
                    if p != self.siblings.current_path() {
                        self.siblings = SiblingList::from_path(&p);
                        self.nav_anim.stage_step(1);
                        self.snap_zoom_reset();
                        self.start_load(&p, 0, cx);
                        cx.notify();
                    }
                }
            }
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let cmd_mod = event.keystroke.modifiers.alt
            || event.keystroke.modifiers.control
            || event.keystroke.modifiers.platform;
        if self.open_with_open {
            if event.keystroke.key.as_str() == "escape" {
                self.open_with_open = false;
                cx.notify();
            }
            return;
        }
        match event.keystroke.key.as_str() {
            "space" => self.quit_cleanly(cx),
            "escape" => {
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                    cx.notify();
                } else {
                    self.quit_cleanly(cx);
                }
            }
            "f" if !cmd_mod => {
                self.open_with_open = false;
                window.toggle_fullscreen();
                cx.notify();
            }
            "c" if cmd_mod => {
                self.copy_current(cx);
            }
            "up" => {
                self.step_sibling(-1, cx);
                self.sync_window_title(window);
                cx.notify();
            }
            "down" => {
                self.step_sibling(1, cx);
                self.sync_window_title(window);
                cx.notify();
            }
            "left" => {
                if self.is_media_document() {
                    self.skip_media_by(-SKIP_INTERVAL_US);
                } else {
                    self.step_pdf_page(-1, cx);
                }
                cx.notify();
            }
            "right" => {
                if self.is_media_document() {
                    self.skip_media_by(SKIP_INTERVAL_US);
                } else {
                    self.step_pdf_page(1, cx);
                }
                cx.notify();
            }
            "k" | "p" if !cmd_mod => {
                if self.is_media_document() {
                    self.toggle_media_play();
                    cx.notify();
                }
            }
            "m" if !cmd_mod => {
                if self.is_media_document() {
                    self.toggle_media_mute();
                    cx.notify();
                }
            }
            "pageup" => {
                if self.is_pdf_document() {
                    self.step_pdf_page(-1, cx);
                } else {
                    let step = self.scrollbar.visible_items.saturating_sub(1).max(1) as isize;
                    self.scrollbar.scroll_by(-step);
                }
                cx.notify();
            }
            "pagedown" => {
                if self.is_pdf_document() {
                    self.step_pdf_page(1, cx);
                } else {
                    let step = self.scrollbar.visible_items.saturating_sub(1).max(1) as isize;
                    self.scrollbar.scroll_by(step);
                }
                cx.notify();
            }
            "home" => {
                if self.is_pdf_document() {
                    self.jump_pdf_page(0, cx);
                } else {
                    self.scrollbar.offset = 0;
                }
                cx.notify();
            }
            "end" => {
                if self.is_pdf_document() {
                    self.jump_pdf_page(usize::MAX, cx);
                } else {
                    self.scrollbar.scroll_by(isize::MAX / 2);
                }
                cx.notify();
            }
            "enter" => {
                if event.keystroke.modifiers.alt {
                    self.open_with_open = false;
                    window.toggle_fullscreen();
                    cx.notify();
                } else {
                    self.open_current(cx);
                }
            }
            _ => match event.keystroke.key_char.as_deref() {
                Some("+") | Some("=") if self.is_zoomable_active() => {
                    self.apply_zoom_step(1);
                    cx.notify();
                }
                Some("-") if self.is_zoomable_active() => {
                    self.apply_zoom_step(-1);
                    cx.notify();
                }
                Some("0") if self.is_zoomable_active() => {
                    self.reset_zoom();
                    cx.notify();
                }
                _ => {}
            },
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(p) => (p.x, p.y),
            ScrollDelta::Pixels(p) => (f32::from(p.x) / 24.0, f32::from(p.y) / 24.0),
        };
        let zoom_mod =
            event.modifiers.control || event.modifiers.alt || event.modifiers.platform;
        if zoom_mod && self.is_zoomable_active() {
            if dy > 0.05 {
                self.apply_zoom_step(1);
                cx.notify();
            } else if dy < -0.05 {
                self.apply_zoom_step(-1);
                cx.notify();
            }
            return;
        }
        if self.is_zoomable_active() && self.pan_zoom.can_pan() {
            if self.pan_zoom.scroll_pan(dx * 36.0, dy * 36.0) {
                cx.notify();
            }
            return;
        }
        if dy > 0.1 {
            self.scrollbar.scroll_by(-3);
            cx.notify();
        } else if dy < -0.1 {
            self.scrollbar.scroll_by(3);
            cx.notify();
        }
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.media_controls.scrubbing_timeline {
            let frac = scrub_fraction(
                f32::from(event.position.x),
                self.media_scrub_bounds.0,
                self.media_scrub_bounds.1,
            );
            let target = (frac as f64 * self.media_controls.duration_us.max(0) as f64) as i64;
            self.seek_media_to(target);
            cx.notify();
            return;
        }
        if self.media_controls.dragging_volume {
            let frac = scrub_fraction(
                f32::from(event.position.x),
                self.media_volume_bounds.0,
                self.media_volume_bounds.1,
            );
            self.apply_media_volume(frac);
            cx.notify();
            return;
        }
        if self.pan_zoom.is_dragging() {
            if self
                .pan_zoom
                .drag_to(f32::from(event.position.x), f32::from(event.position.y))
            {
                cx.notify();
            }
            return;
        }
        if self.scrollbar.is_dragging() {
            let y = f32::from(event.position.y);
            if self.scrollbar.drag_to(y, self.last_track_travel) {
                cx.notify();
            }
        }
    }

    fn on_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.media_controls.scrubbing_timeline || self.media_controls.dragging_volume {
            self.media_controls.scrubbing_timeline = false;
            self.media_controls.dragging_volume = false;
            cx.notify();
        }
        if self.pan_zoom.is_dragging() {
            self.pan_zoom.end_drag();
            cx.notify();
        }
        if self.scrollbar.is_dragging() {
            self.scrollbar.end_drag();
            cx.notify();
        }
    }

    fn render_zoomable_sheet(
        &mut self,
        img_dims: (u32, u32),
        handle: Arc<RenderImage>,
        sheet_bg: u32,
        vp_dims: (f32, f32),
        allow_upscale_fit: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (img_w, img_h) = img_dims;
        let (vp_w, vp_h) = vp_dims;
        let mat_bg = if self.theme.is_dark() {
            tint_color(self.theme.panel_bg, 1.18)
        } else {
            0xeaeaea
        };
        let border_col = tint_color(self.theme.panel_bg, B_DARKEN_2_TINT);
        let inner_w = (vp_w - 22.0).max(160.0);
        let inner_h = (vp_h - 10.0).max(160.0);
        let avail_w = (inner_w - 24.0).max(120.0);
        let avail_h = (inner_h - 24.0).max(120.0);
        let raw_fit = (avail_w / (img_w.max(1) as f32)).min(avail_h / (img_h.max(1) as f32));
        let fit = if allow_upscale_fit {
            raw_fit
        } else {
            raw_fit.min(1.0)
        };
        let target_scale = fit * (self.pan_zoom.zoom_percent as f32 / 100.0);
        let target_w = ((img_w as f32) * target_scale).max(32.0);
        let target_h = ((img_h as f32) * target_scale).max(32.0);
        let draw_scale = fit * (self.sampled_zoom / 100.0);
        let draw_w = ((img_w as f32) * draw_scale).max(32.0);
        let draw_h = ((img_h as f32) * draw_scale).max(32.0);

        self.scrollbar.update_bounds(0, 1);
        self.pan_zoom
            .update_bounds(target_w + 24.0, target_h + 24.0, inner_w, inner_h);

        let mut sheet = div()
            .flex_shrink_0()
            .bg(rgb(sheet_bg))
            .border_1()
            .border_color(rgb(border_col))
            .child(img(handle).w(px(draw_w)).h(px(draw_h)));

        if self.pan_zoom.can_pan() {
            let draw_max_x = ((draw_w + 24.0 - inner_w) * 0.5).max(0.0);
            let draw_max_y = ((draw_h + 24.0 - inner_h) * 0.5).max(0.0);
            sheet = sheet
                .left(px(self.pan_zoom.pan_x.clamp(-draw_max_x, draw_max_x)))
                .top(px(self.pan_zoom.pan_y.clamp(-draw_max_y, draw_max_y)));
        }

        div()
            .size_full()
            .bg(rgb(mat_bg))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                    this.open_with_open = false;
                    if this
                        .pan_zoom
                        .begin_drag(f32::from(ev.position.x), f32::from(ev.position.y))
                    {
                        cx.notify();
                    }
                }),
            )
            .child(sheet)
    }

    fn render_open_with_menu(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let m = self.theme.metrics();
        let chrome = QuickLookChromeMetrics::from_theme(&self.theme);
        let is_dark = self.theme.is_dark();
        let menu_bg = if is_dark {
            tint_color(self.theme.panel_bg, 0.90)
        } else {
            tint_color(self.theme.panel_bg, 0.96)
        };
        let border_col = tint_color(self.theme.panel_bg, B_DARKEN_3_TINT);
        let muted_fg = muted_panel_text(&self.theme);
        let sel_bg = self.theme.list_selected_bg;
        let sel_fg = self.theme.list_selected_text;

        let mut menu = div()
            .min_w(px(chrome.open_with_min_w))
            .max_w(px(chrome.open_with_max_w))
            .bg(rgb(menu_bg))
            .border_1()
            .border_color(rgb(border_col))
            .rounded(px(3.0))
            .shadow_md()
            .py(px(4.0))
            .flex()
            .flex_col()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _ev, _win, cx| {
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .px(px(10.0))
                    .py(px(4.0))
                    .text_size(px(m.sub_font))
                    .text_color(rgb(muted_fg))
                    .child(self.catalog.tr("Open With…").to_string()),
            )
            .child(div().my(px(2.0)).child(renku_separator(&self.theme)));

        if self.supporting_apps.is_empty() {
            menu = menu.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .text_size(px(m.plain_font))
                    .text_color(rgb(muted_fg))
                    .child(self.catalog.tr("No other apps available").to_string()),
            );
        } else {
            let apps = self.supporting_apps.clone();
            for app in apps {
                let icon = self.icons.get_or_load(&app.app_path, 16);
                let sig = app.signature.clone();
                menu = menu.child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(5.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(m.plain_font))
                        .text_color(rgb(self.theme.panel_text))
                        .hover(move |s| s.bg(rgb(sel_bg)).text_color(rgb(sel_fg)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _win, cx| {
                                cx.stop_propagation();
                                this.open_with_selected(&sig, cx);
                            }),
                        )
                        .child(render_icon_slot(
                            icon,
                            16.0,
                            self.theme.control_highlight,
                            "A",
                        ))
                        .child(
                            div()
                                .flex_1()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(app.name),
                        ),
                );
            }
        }
        let mut anchor = div()
            .absolute()
            .top(px(chrome.open_with_top))
            .right(px(12.0));
        if self.animate_ui {
            anchor = anchor.child(menu.with_appear_transition(
                "ql-open-with-pop",
                Transition::move_edge(Edge::Top, 8.0).combined(Transition::opacity()),
                Motion::ease_out(ms(QUICKLOOK_OPEN_WITH_MS)),
            ));
        } else {
            anchor = anchor.child(menu);
        }
        anchor
    }

    fn render_viewport(
        &mut self,
        vp_w: f32,
        vp_h: f32,
        show_loading: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let m = self.theme.metrics();
        let mat_bg = if self.theme.is_dark() {
            tint_color(self.theme.panel_bg, 1.18)
        } else {
            0xeaeaea
        };
        let border_col = tint_color(self.theme.panel_bg, B_DARKEN_2_TINT);

        let content_el: gpui::Div = if show_loading
            && let Some((loading_path, started_at)) =
                self.loading.as_ref().map(|l| (l.path.clone(), l.started_at))
        {
            let mut rctx = EmbedRenderCtx {
                theme: &self.theme,
                catalog: &self.catalog,
                icons: &mut self.icons,
                scrollbar: &mut self.scrollbar,
            };
            render_loading_stage(&mut rctx, &loading_path, started_at)
        } else if let Some(doc) = self.document.clone() {
            match &doc.body {
            PreviewBody::Image { image, .. } => {
                if let Some(handle) = self.rendered_image.clone() {
                    self.render_zoomable_sheet(
                        (image.width, image.height),
                        handle,
                        self.theme.doc_bg,
                        (vp_w, vp_h),
                        false,
                        cx,
                    )
                } else {
                    self.scrollbar.update_bounds(0, 1);
                    div()
                        .size_full()
                        .bg(rgb(mat_bg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.catalog.tr("Unable to preview file").to_string())
                }
            }
            PreviewBody::AnimatedImage { frames, .. } => {
                if let (Some(frame), Some(handle)) = (
                    frames.get(self.anim_frame_idx).or_else(|| frames.first()),
                    self.rendered_image.clone(),
                ) {
                    self.render_zoomable_sheet(
                        (frame.width, frame.height),
                        handle,
                        self.theme.doc_bg,
                        (vp_w, vp_h),
                        false,
                        cx,
                    )
                } else {
                    self.scrollbar.update_bounds(0, 1);
                    div()
                        .size_full()
                        .bg(rgb(mat_bg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.catalog.tr("Unable to preview file").to_string())
                }
            }
            PreviewBody::Svg {
                image,
                source_lines,
                truncated,
                ..
            } => {
                if self.show_source && !source_lines.is_empty() {
                    render_code_lines(&self.theme, &self.catalog, &mut self.scrollbar, source_lines, *truncated, vp_h)
                } else if let Some(handle) = self.rendered_image.clone() {
                    self.render_zoomable_sheet(
                        (image.width, image.height),
                        handle,
                        self.theme.doc_bg,
                        (vp_w, vp_h),
                        false,
                        cx,
                    )
                } else {
                    self.scrollbar.update_bounds(0, 1);
                    div()
                        .size_full()
                        .bg(rgb(mat_bg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.catalog.tr("Unable to preview file").to_string())
                }
            }
            PreviewBody::Font { specimen, .. } => {
                if let Some(handle) = self.rendered_image.clone() {
                    self.render_zoomable_sheet(
                        (specimen.width, specimen.height),
                        handle,
                        self.theme.doc_bg,
                        (vp_w, vp_h),
                        false,
                        cx,
                    )
                } else {
                    self.scrollbar.update_bounds(0, 1);
                    div()
                        .size_full()
                        .bg(rgb(mat_bg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.catalog.tr("Unable to preview file").to_string())
                }
            }
            PreviewBody::Table {
                headers,
                rows,
                numeric_cols,
                truncated,
                source_lines,
                ..
            } => {
                if self.show_source {
                    render_code_lines(&self.theme, &self.catalog, &mut self.scrollbar, source_lines, *truncated, vp_h)
                } else {
                    let mut rctx = EmbedRenderCtx {
                        theme: &self.theme,
                        catalog: &self.catalog,
                        icons: &mut self.icons,
                        scrollbar: &mut self.scrollbar,
                    };
                    render_table_document(
                        &mut rctx,
                        headers,
                        rows,
                        numeric_cols,
                        *truncated,
                        vp_h,
                    )
                }
            }
            PreviewBody::Pdf {
                page,
                total_pages,
                rendered,
                summary_lines,
            } => {
                if let (Some(img_data), Some(handle)) = (rendered, self.rendered_image.clone()) {
                    self.render_zoomable_sheet(
                        (img_data.width, img_data.height),
                        handle,
                        0xffffff,
                        (vp_w, vp_h),
                        true,
                        cx,
                    )
                } else {
                    let mut rctx = EmbedRenderCtx {
                        theme: &self.theme,
                        catalog: &self.catalog,
                        icons: &mut self.icons,
                        scrollbar: &mut self.scrollbar,
                    };
                    render_pdf_fallback_sheet(
                        &mut rctx,
                        &doc.path,
                        &doc.file_name,
                        *page,
                        *total_pages,
                        summary_lines,
                    )
                }
            }
            PreviewBody::Text {
                lines, truncated, ..
            } => render_code_lines(&self.theme, &self.catalog, &mut self.scrollbar, lines, *truncated, vp_h),
            PreviewBody::Markdown {
                blocks,
                source_lines,
                truncated,
                ..
            } => {
                if self.show_source {
                    render_code_lines(&self.theme, &self.catalog, &mut self.scrollbar, source_lines, *truncated, vp_h)
                } else {
                    render_markdown_document(&self.theme, &self.catalog, &mut self.scrollbar, blocks, *truncated, vp_h)
                }
            }
            PreviewBody::Media {
                kind,
                format_label,
                codec_summary,
                title,
                artist,
                ..
            } => {
                self.scrollbar.update_bounds(0, 1);
                let stage_left = 10.0;
                let stage_w = (vp_w - 20.0).max(280.0);
                let stage_h = (vp_h - 14.0).max(160.0);
                let font_scale = theme_font_scale(&self.theme);
                self.media_volume_bounds = volume_track_bounds(stage_left, stage_w, font_scale);
                self.media_scrub_bounds = timeline_track_bounds(stage_left, stage_w, font_scale);
                let scrub_w = self.media_scrub_bounds.1;

                let volume_capsule = render_volume_capsule(
                    &self.theme,
                    &self.media_controls,
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        if this.open_with_open {
                            this.open_with_open = false;
                            cx.notify();
                        }
                    }),
                    cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.media_controls.dragging_volume = true;
                        let frac = scrub_fraction(
                            f32::from(ev.position.x),
                            this.media_volume_bounds.0,
                            this.media_volume_bounds.1,
                        );
                        this.apply_media_volume(frac);
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.toggle_media_mute();
                        cx.notify();
                    }),
                );

                let transport_capsule = render_transport_capsule(
                    &self.theme,
                    &self.media_controls,
                    scrub_w,
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        if this.open_with_open {
                            this.open_with_open = false;
                            cx.notify();
                        }
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.skip_media_by(-SKIP_INTERVAL_US);
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.toggle_media_play();
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.skip_media_by(SKIP_INTERVAL_US);
                        cx.notify();
                    }),
                    cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.media_controls.scrubbing_timeline = true;
                        let frac = scrub_fraction(
                            f32::from(ev.position.x),
                            this.media_scrub_bounds.0,
                            this.media_scrub_bounds.1,
                        );
                        let target = (frac as f64
                            * this.media_controls.duration_us.max(0) as f64)
                            as i64;
                        this.seek_media_to(target);
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.open_with_open = false;
                        this.cycle_media_speed();
                        cx.notify();
                    }),
                );

                match kind {
                    MediaKind::Audio => {
                        let stream_meta = self.media_session.as_ref().map(|s| {
                            let ch = match s.info.audio_channels {
                                1 => self.catalog.tr("Mono").to_string(),
                                2 => self.catalog.tr("Stereo").to_string(),
                                n if n > 2 => {
                                    let count = n.to_string();
                                    self.catalog.tr_fmt("{n} ch", &[("{n}", count.as_str())])
                                }
                                _ => String::new(),
                            };
                            let khz = if s.info.audio_sample_rate > 0 {
                                format!("{:.1} kHz", s.info.audio_sample_rate as f32 / 1000.0)
                            } else {
                                String::new()
                            };
                            let mut parts = vec![format_label.clone()];
                            if !khz.is_empty() {
                                parts.push(khz);
                            }
                            if !ch.is_empty() {
                                parts.push(ch);
                            }
                            parts.join(" · ")
                        }).or_else(|| Some(codec_summary.clone()));

                        let unavailable = if self.media_session.is_none() {
                            Some(self.catalog.tr("Playback unavailable"))
                        } else {
                            None
                        };
                        render_audio_stage(
                            &self.theme,
                            self.media_cover_art.clone(),
                            title.as_deref(),
                            artist.as_deref(),
                            self.catalog.tr("Duration"),
                            self.media_controls.duration_us,
                            stream_meta.as_deref(),
                            unavailable,
                            volume_capsule,
                            transport_capsule,
                        )
                    }
                    MediaKind::Video => render_video_stage(
                        &self.theme,
                        self.media_video_frame.clone(),
                        stage_w,
                        stage_h,
                        self.catalog.tr("Playback unavailable"),
                        cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                            this.open_with_open = false;
                            this.toggle_media_play();
                            cx.notify();
                        }),
                        volume_capsule,
                        transport_capsule,
                    ),
                }
            }
            PreviewBody::Folder {
                sample_entries, ..
            } => render_folder_entries(&self.theme, &self.catalog, &mut self.scrollbar, sample_entries, vp_h),
            PreviewBody::Metadata { details, bfs_attrs } => {
                let mut rctx = EmbedRenderCtx {
                    theme: &self.theme,
                    catalog: &self.catalog,
                    icons: &mut self.icons,
                    scrollbar: &mut self.scrollbar,
                };
                render_metadata_view(
                    &mut rctx,
                    &doc.path,
                    &doc.file_name,
                    details,
                    bfs_attrs,
                    vp_h,
                )
            }
        }
        } else {
            self.scrollbar.update_bounds(0, 1);
            if self.loading.is_some() {
                // During the initial 60 ms grace window before the first decode
                // finishes, keep a calm recessed mat rather than flashing error text.
                div().size_full().bg(rgb(mat_bg))
            } else {
                div()
                    .size_full()
                    .bg(rgb(mat_bg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(m.plain_font))
                    .text_color(rgb(tint_color(self.theme.panel_text, 0.6)))
                    .child(self.catalog.tr("Unable to preview file").to_string())
            }
        };

        let animated_content: gpui::AnyElement = if self.animate_ui {
            let nav_gen = self.nav_anim.generation();
            let nav_tl = self.nav_anim.slide_timeline();
            content_el
                .with_keyframes("ql-vp-nav", nav_gen, nav_tl, |el, (alpha, dx)| {
                    if dx.abs() < 0.01 && (alpha - 1.0).abs() < 0.001 {
                        el
                    } else {
                        el.relative().left(px(dx)).opacity(alpha.clamp(0.0, 1.0))
                    }
                })
                .into_any_element()
        } else {
            content_el.into_any_element()
        };

        let mut scroll_inner = div()
            .size_full()
            .flex()
            .flex_row()
            .border_1()
            .border_color(rgb(border_col))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(div().flex_1().h_full().overflow_hidden().child(animated_content));

        if self.scrollbar.is_scrollable() {
            let arrow_count = if self.theme.double_arrows { 4.0 } else { 2.0 };
            let track_h = (vp_h - arrow_count * m.scrollbar_breadth).max(m.min_knob_size);
            let (_, _, travel) = self.scrollbar.thumb_geometry(
                track_h,
                self.theme.proportional_scrollbar,
                m.min_knob_size,
            );
            self.last_track_travel = travel;

            let entity = cx.entity().clone();
            let entity_page = entity.clone();
            scroll_inner = scroll_inner.child(renku_vertical_scrollbar(
                &self.theme,
                &self.scrollbar,
                vp_h,
                move |delta, _win, app| {
                    entity.update(app, |this, cx| {
                        this.open_with_open = false;
                        this.scrollbar.scroll_by(delta);
                        cx.notify();
                    });
                },
                move |delta, _win, app| {
                    entity_page.update(app, |this, cx| {
                        this.open_with_open = false;
                        this.scrollbar.scroll_by(delta);
                        cx.notify();
                    });
                },
                cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                    this.open_with_open = false;
                    this.scrollbar.begin_drag(f32::from(ev.position.y));
                    cx.notify();
                }),
            ));
        }

        div()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .overflow_hidden()
            .px(px(8.0))
            .py(px(6.0))
            .bg(rgb(self.theme.panel_bg))
            .child(recessed_outer_frame(&self.theme, true, scroll_inner))
    }
}

impl Focusable for QuickLookView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for QuickLookView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focus_handle.is_focused(window) {
            window.focus(&self.focus_handle, cx);
        }
        self.poll_tracker_ipc(cx);
        self.poll_media_playback();
        self.advance_animated_image();
        for old in self.stale_images.drain(..) {
            let _ = window.drop_image(old);
        }
        for old_icon in self.icons.take_evicted() {
            let _ = window.drop_image(old_icon);
        }
        renku_kit::flush_evicted_kit_images(window, cx);
        self.sync_window_title(window);
        self.sampled_zoom = clamp_sampled_zoom(
            self.animated_zoom.sample(window, cx),
            self.pan_zoom.zoom_percent,
        );
        let has_existing_doc = self.document.is_some();
        let show_loading = self
            .loading
            .as_ref()
            .is_some_and(|l| l.is_indicator_visible(has_existing_doc));
        let is_animated_active = !show_loading
            && self
                .document
                .as_deref()
                .is_some_and(PreviewDocument::is_animated);
        if should_request_animation_frame(
            self.is_media_document() && !show_loading,
            self.media_controls.playing,
            is_animated_active,
            show_loading,
        ) {
            window.request_animation_frame();
        }

        let m = self.theme.metrics();
        let chrome = QuickLookChromeMetrics::from_theme(&self.theme);
        let vp_size = window.viewport_size();
        let vp_w = f32::from(vp_size.width).max(320.0);
        let vp_h = (f32::from(vp_size.height) - chrome.viewport_deduction_h).max(160.0);

        let cur_path = self.siblings.current_path().to_path_buf();
        let toolbar_icon = self
            .icons
            .get_or_load(&cur_path, chrome.toolbar_icon_px as u32);
        let loading_same_pdf_pages = self.loading.as_ref().and_then(|l| {
            let doc = self.document.as_deref()?;
            if doc.path != l.path {
                return None;
            }
            match &doc.body {
                PreviewBody::Pdf { total_pages, .. } if *total_pages > 1 => {
                    Some((l.page, *total_pages))
                }
                _ => None,
            }
        });
        let subtitle = if show_loading {
            if let Some((target_page, total_pages)) = loading_same_pdf_pages {
                format!(
                    "{} {} {} {}",
                    self.catalog.tr("Page"),
                    target_page + 1,
                    self.catalog.tr("of"),
                    total_pages
                )
            } else if let Some(sz) = self.loading.as_ref().and_then(|l| l.size_label.as_ref()) {
                sz.clone()
            } else {
                self.catalog.tr("Loading…").to_string()
            }
        } else {
            self.document
                .as_ref()
                .map(|d| d.toolbar_subtitle(&self.catalog))
                .unwrap_or_else(|| self.catalog.tr("No file selected").to_string())
        };
        let has_source_toggle = !show_loading
            && self
                .document
                .as_deref()
                .is_some_and(PreviewDocument::has_source_toggle);
        let is_zoomable = !show_loading
            && !self.show_source
            && self
                .document
                .as_deref()
                .is_some_and(PreviewDocument::is_image_or_pdf);
        let has_multi_page = loading_same_pdf_pages.is_some()
            || (!show_loading
                && matches!(
                    self.document.as_ref().map(|d| &d.body),
                    Some(PreviewBody::Pdf { total_pages, .. }) if *total_pages > 1
                ));
        let is_media = !show_loading && self.is_media_document();
        let primary_label = self.catalog.tr("Open").to_string();

        let status_left = if show_loading || (self.loading.is_some() && self.document.is_none()) {
            format_status_location(&cur_path)
        } else {
            self.document
                .as_ref()
                .map(|d| {
                    let kind_tr = self.catalog.tr(d.kind_key);
                    let fmt_tr = self.catalog.tr(&d.format_label);
                    let type_part = if kind_tr.eq_ignore_ascii_case(fmt_tr)
                        || fmt_tr.starts_with("PDF ")
                    {
                        fmt_tr.to_string()
                    } else {
                        format!("{kind_tr} · {fmt_tr}")
                    };
                    format!(
                        "{type_part}  ·  {} {}  ·  {}",
                        self.catalog.tr("Modified"),
                        d.modified_label,
                        format_status_location(&d.path)
                    )
                })
                .unwrap_or_else(|| format_status_location(&cur_path))
        };

        let mut right_controls = div().flex().flex_row().items_center().gap(px(6.0));
        let has_view_controls = has_source_toggle || has_multi_page || is_zoomable;
        if has_source_toggle {
            let toggle_label = if self.show_source {
                self.catalog.tr("Preview").to_string()
            } else {
                self.catalog.tr("Source").to_string()
            };
            right_controls = right_controls.child(renku_button(
                &self.theme,
                toggle_label,
                ButtonStyle::Compact,
                cx.listener(|this, _ev, _win, cx| {
                    cx.stop_propagation();
                    this.open_with_open = false;
                    this.show_source = !this.show_source;
                    this.scrollbar.offset = 0;
                    cx.notify();
                }),
            ));
        }
        if has_multi_page {
            right_controls = right_controls.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.compact_btn_w,
                        div().child("<"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.open_with_open = false;
                            this.step_pdf_page(-1, cx);
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.compact_btn_w,
                        div().child(">"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.open_with_open = false;
                            this.step_pdf_page(1, cx);
                            cx.notify();
                        }),
                    )),
            );
        }
        if is_zoomable {
            right_controls = right_controls.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.compact_btn_w,
                        div().child("-"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.open_with_open = false;
                            this.apply_zoom_step(-1);
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.zoom_btn_w,
                        div().child(format!("{}%", self.pan_zoom.zoom_percent)),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.open_with_open = false;
                            this.reset_zoom();
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.compact_btn_w,
                        div().child("+"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.open_with_open = false;
                            this.apply_zoom_step(1);
                            cx.notify();
                        }),
                    )),
            );
        }
        if has_view_controls {
            right_controls = right_controls.child(
                div()
                    .w(px(1.0))
                    .h(px((18.0 * chrome.font_scale).round()))
                    .mx(px(1.0))
                    .bg(rgb(tint_color(self.theme.panel_bg, B_DARKEN_2_TINT))),
            );
        }
        let copy_label = if self.is_copied_active() {
            self.catalog.tr("Copied").to_string()
        } else {
            self.catalog.tr("Copy").to_string()
        };
        let fs_label = if window.is_fullscreen() {
            self.catalog.tr("Exit Fullscreen").to_string()
        } else {
            self.catalog.tr("Fullscreen").to_string()
        };
        right_controls = right_controls
            .child(renku_button(
                &self.theme,
                copy_label,
                ButtonStyle::Compact,
                cx.listener(|this, _ev, _win, cx| {
                    cx.stop_propagation();
                    this.copy_current(cx);
                }),
            ))
            .child(renku_button(
                &self.theme,
                fs_label,
                ButtonStyle::Compact,
                cx.listener(|this, _ev, win, cx| {
                    cx.stop_propagation();
                    this.open_with_open = false;
                    win.toggle_fullscreen();
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(renku_button(
                        &self.theme,
                        primary_label,
                        ButtonStyle::Default,
                        cx.listener(|this, _ev, _win, cx| this.open_current(cx)),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        chrome.chevron_btn_w,
                        render_down_chevron(self.theme.control_text),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.toggle_open_with_menu();
                            cx.notify();
                        }),
                    )),
            );

        let viewport = self.render_viewport(vp_w, vp_h, show_loading, cx);
        let open_with_overlay = self
            .open_with_open
            .then(|| self.render_open_with_menu(cx));
        let copied_hud = self.is_copied_active().then(|| {
            let hud_bg = if self.theme.is_dark() {
                0x1b2430
            } else {
                0x243040
            };
            let pill = div()
                .px(px(14.0))
                .py(px(6.0))
                .rounded(px(14.0))
                .bg(rgb(hud_bg))
                .border_1()
                .border_color(rgb(self.theme.control_highlight))
                .shadow_md()
                .text_size(px(m.plain_font))
                .text_color(rgb(0xffffff))
                .child(self.catalog.tr("Copied").to_string());
            let mut holder = div()
                .absolute()
                .bottom(px(if is_media { 112.0 } else { 42.0 }))
                .left(px(0.0))
                .right(px(0.0))
                .flex()
                .justify_center();
            if self.animate_ui {
                holder = holder.child(pill.with_appear_transition(
                    "ql-copied-hud",
                    Transition::move_edge(Edge::Bottom, 6.0).combined(Transition::opacity()),
                    Motion::ease_out(ms(QUICKLOOK_COPIED_HUD_MS)),
                ));
            } else {
                holder = holder.child(pill);
            }
            holder
        });

        let panel_chrome = div()
            .size_full()
            .flex()
            .flex_col()
            // Authentic Haiku Toolbar with generous vertical padding for Default button bezel
            .child(
                div()
                    .w_full()
                    .h(px(chrome.toolbar_h))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .bg(rgb(self.theme.panel_bg))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .overflow_hidden()
                            .child(render_icon_slot(
                                toolbar_icon,
                                chrome.toolbar_icon_px,
                                self.theme.control_highlight,
                                "QL",
                            ))
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_size(px(m.plain_font))
                                    .text_color(rgb(self.theme.panel_text))
                                    .child(subtitle),
                            ),
                    )
                    .child(right_controls),
            )
            .child(renku_separator(&self.theme))
            // Main Preview Viewport
            .child(viewport)
            .child(renku_separator(&self.theme))
            // Bottom Status Bar
            .child(
                div()
                    .w_full()
                    .h(px(chrome.status_h))
                    .flex_shrink_0()
                    .px(px(10.0))
                    .bg(rgb(self.theme.panel_bg))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(m.sub_font))
                            .text_color(rgb(muted_panel_text(&self.theme)))
                            .child(status_left),
                    )
                    .child({
                        let mut hints = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0));
                        if has_multi_page || is_media {
                            let lr_label = if is_media {
                                self.catalog.tr("Seek").to_string()
                            } else {
                                self.catalog.tr("Pages").to_string()
                            };
                            hints = hints.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(renku_keycap(
                                        &self.theme,
                                        self.catalog.tr("Left/Right"),
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(m.sub_font))
                                            .text_color(rgb(self.theme.panel_text))
                                            .child(lr_label),
                                    ),
                            );
                        }
                        hints
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(renku_keycap(&self.theme, self.catalog.tr("Up/Down")))
                                    .child(
                                        div()
                                            .text_size(px(m.sub_font))
                                            .text_color(rgb(self.theme.panel_text))
                                            .child(self.catalog.tr("Next File").to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _win, cx| this.quit_cleanly(cx)),
                                    )
                                    .child(renku_keycap(&self.theme, self.catalog.tr("Space")))
                                    .child(
                                        div()
                                            .text_size(px(m.sub_font))
                                            .text_color(rgb(self.theme.panel_text))
                                            .child(self.catalog.tr("Close").to_string()),
                                    ),
                            )
                    }),
            );

        let chrome_el: gpui::AnyElement = if self.animate_ui {
            panel_chrome
                .with_appear_transition(
                    "ql-panel-appear",
                    Transition::move_edge(Edge::Bottom, QUICKLOOK_APPEAR_OFFSET_Y)
                        .combined(Transition::opacity()),
                    Motion::ease_out_cubic(ms(QUICKLOOK_APPEAR_MS)).warmup_frames(1),
                )
                .into_any_element()
        } else {
            panel_chrome.into_any_element()
        };

        let mut root = div()
            .relative()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _win, cx| {
                    if this.open_with_open {
                        this.open_with_open = false;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .size_full()
            .overflow_hidden()
            .bg(rgb(self.theme.panel_bg))
            .child(chrome_el);
        if let Some(hud) = copied_hud {
            root = root.child(hud);
        }
        if let Some(menu) = open_with_overlay {
            root = root.child(menu);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn make_key(name: &str, size: u64, page: usize, render_dim: u32) -> RenderImageCacheKey {
        RenderImageCacheKey {
            path: PathBuf::from(name),
            size_bytes: size,
            modified: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            page,
            render_dim,
        }
    }

    #[test]
    fn render_image_cache_reuses_handles_and_returns_lru_evictions_for_atlas_drop() {
        let mut cache: BoundedImageCache<u32> = BoundedImageCache::new(3);
        let k1 = make_key("/a.pdf", 100, 0, 1400);
        let k2 = make_key("/a.pdf", 100, 1, 1400);
        let k3 = make_key("/a.pdf", 100, 2, 1400);
        let k4 = make_key("/b.pdf", 200, 0, 1400);

        assert_eq!(cache.insert(k1.clone(), 10), None);
        assert_eq!(cache.insert(k2.clone(), 20), None);
        assert_eq!(cache.insert(k3.clone(), 30), None);
        assert_eq!(cache.len(), 3);

        // Accessing k1 promotes it to MRU so k2 becomes the LRU victim.
        assert_eq!(cache.get(&k1), Some(10));
        assert_eq!(cache.insert(k4.clone(), 40), Some(20));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&k2), None);
        assert_eq!(cache.get(&k1), Some(10));
        assert_eq!(cache.get(&k3), Some(30));
        assert_eq!(cache.get(&k4), Some(40));

        // File size change or higher-res PDF zoom tier produces a distinct cache key.
        let k1_modified = make_key("/a.pdf", 101, 0, 1400);
        let k1_zoomed = make_key("/a.pdf", 100, 0, 1950);
        assert_eq!(cache.get(&k1_modified), None);
        assert_eq!(cache.get(&k1_zoomed), None);
    }

    #[test]
    fn chrome_metrics_scale_cleanly_for_1x_18pt_and_2x_hidpi() {
        let m1 = QuickLookChromeMetrics::for_scale(1.0);
        assert_eq!(m1.toolbar_h, 52.0);
        assert_eq!(m1.status_h, 30.0);
        assert_eq!(m1.open_with_top, 48.0);
        assert_eq!(m1.viewport_deduction_h, 96.0);
        assert_eq!(m1.zoom_btn_w, 50.0);
        assert_eq!(m1.compact_btn_w, 28.0);

        let m15 = QuickLookChromeMetrics::for_scale(1.5);
        assert_eq!(m15.toolbar_h, 78.0);
        assert_eq!(m15.status_h, 45.0);
        assert_eq!(m15.open_with_top, 72.0);
        assert_eq!(m15.viewport_deduction_h, 137.0);
        assert_eq!(m15.zoom_btn_w, 75.0);
        assert_eq!(m15.compact_btn_w, 42.0);

        let m2 = QuickLookChromeMetrics::for_scale(2.0);
        assert_eq!(m2.toolbar_h, 104.0);
        assert_eq!(m2.status_h, 60.0);
        assert_eq!(m2.open_with_top, 96.0);
        assert_eq!(m2.viewport_deduction_h, 178.0);
        assert_eq!(m2.zoom_btn_w, 100.0);
        assert_eq!(m2.compact_btn_w, 56.0);

        // Non-finite and sub-1.0 scales clamp safely to 1.0x.
        assert_eq!(QuickLookChromeMetrics::for_scale(f32::NAN), m1);
        assert_eq!(QuickLookChromeMetrics::for_scale(0.5), m1);
    }

    #[test]
    fn animation_frame_policy_only_ticks_during_active_media_animation_or_loading() {
        assert!(!should_request_animation_frame(false, false, false, false));
        assert!(!should_request_animation_frame(false, true, false, false));
        assert!(!should_request_animation_frame(true, false, false, false));
        assert!(should_request_animation_frame(true, true, false, false));
        assert!(should_request_animation_frame(false, false, true, false));
        assert!(should_request_animation_frame(false, false, false, true));
        assert!(should_request_animation_frame(true, false, false, true));
    }

    mod headless_ui {
        use super::*;
        use gpui::{
            AppContext, Application, Bounds, Keystroke, Modifiers, PlatformInput, Point,
            ScrollSource, TouchPhase, WindowBounds, WindowOptions, size,
        };
        use gpui_renku::RenkuPlatform;
        use renku_quicklook::media::MediaMetadata;
        use std::cell::Cell;
        use std::rc::Rc;

        fn mouse_down(button: MouseButton, x: f32, y: f32) -> PlatformInput {
            PlatformInput::MouseDown(MouseDownEvent {
                button,
                position: Point::new(px(x), px(y)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            })
        }

        fn mouse_move(pressed: Option<MouseButton>, x: f32, y: f32) -> PlatformInput {
            PlatformInput::MouseMove(MouseMoveEvent {
                position: Point::new(px(x), px(y)),
                pressed_button: pressed,
                modifiers: Modifiers::default(),
            })
        }

        fn mouse_up(button: MouseButton, x: f32, y: f32) -> PlatformInput {
            PlatformInput::MouseUp(MouseUpEvent {
                button,
                position: Point::new(px(x), px(y)),
                modifiers: Modifiers::default(),
                click_count: 1,
            })
        }

        fn scroll_wheel(x: f32, y: f32, delta_y_px: f32) -> PlatformInput {
            PlatformInput::Scroll(ScrollEvent {
                position: Point::new(px(x), px(y)),
                delta: ScrollDelta::Pixels(Point::new(px(0.0), px(delta_y_px))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            })
        }

        fn key_down(key: &str) -> PlatformInput {
            key_down_full(key, None, Modifiers::default())
        }

        fn key_down_char(key: &str, ch: &str) -> PlatformInput {
            key_down_full(key, Some(ch), Modifiers::default())
        }

        fn key_down_full(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> PlatformInput {
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke {
                    modifiers,
                    key: key.to_string(),
                    key_char: key_char.map(str::to_string),
                },
                is_held: false,
                prefer_character_input: false,
            })
        }

        fn alt_mod() -> Modifiers {
            Modifiers {
                alt: true,
                ..Modifiers::default()
            }
        }

        fn ctrl_mod() -> Modifiers {
            Modifiers {
                control: true,
                ..Modifiers::default()
            }
        }

        fn write_two_page_pdf(path: &Path) {
            let pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj\n\
xref\n\
0 5\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000121 00000 n \n\
0000000191 00000 n \n\
trailer << /Size 5 /Root 1 0 R >>\n\
startxref\n\
261\n\
%%EOF\n";
            std::fs::write(path, pdf).unwrap();
        }

        fn write_valid_wav(path: &Path) {
            // Minimal valid PCM WAV header (16-bit mono 44.1kHz, 44 bytes header + 4410 bytes data)
            let data_len: u32 = 4410;
            let riff_len: u32 = 36 + data_len;
            let mut wav = Vec::with_capacity(44 + data_len as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&riff_len.to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
            wav.extend_from_slice(&1u16.to_le_bytes()); // mono
            wav.extend_from_slice(&44100u32.to_le_bytes()); // sample rate
            wav.extend_from_slice(&88200u32.to_le_bytes()); // byte rate
            wav.extend_from_slice(&2u16.to_le_bytes()); // block align
            wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_len.to_le_bytes());
            wav.resize(44 + data_len as usize, 0);
            std::fs::write(path, wav).unwrap();
        }

        fn make_temp_dir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "renku_ql_ui_test_{}_{}",
                tag,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn keyboard_and_toolbar_state_machine_navigation_pdf_zoom_pan_source_copy_and_layered_escape()
        {
            let dir = make_temp_dir("state_machine");
            let md_path = dir.join("01_readme.md");
            let csv_path = dir.join("02_data.csv");
            let svg_path = dir.join("03_icon.svg");
            let pdf_path = dir.join("04_multi.pdf");

            std::fs::write(&md_path, "# QuickLook Test\n\n- Bullet one\n- Bullet two\n").unwrap();
            std::fs::write(&csv_path, "ColA,ColB\n1,Alpha\n2,Beta\n").unwrap();
            std::fs::write(
                &svg_path,
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"240\" height=\"240\"><rect width=\"240\" height=\"240\" fill=\"#336698\"/></svg>",
            )
            .unwrap();
            write_two_page_pdf(&pdf_path);

            let platform = RenkuPlatform::new_headless_software(2);
            let passed = Rc::new(Cell::new(false));
            let passed_app = passed.clone();
            let quit_count = Rc::new(Cell::new(0usize));
            let quit_count_app = quit_count.clone();

            Application::with_platform(platform).run(move |cx| {
                let q = quit_count_app.clone();
                cx.on_app_quit(move |_| {
                    q.set(q.get() + 1);
                    async {}
                })
                .detach();

                let bounds = Bounds::centered(None, size(px(940.0), px(620.0)), cx);
                let init_path = md_path.clone();
                let open_task = cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        titlebar: None,
                        ..Default::default()
                    },
                    move |window, cx| {
                        let theme = HaikuTheme::light();
                        let catalog = Catalog::for_locale("en");
                        cx.new(|cx| {
                            QuickLookView::new(init_path, 0, false, catalog, theme, window, cx)
                        })
                    },
                );

                cx.spawn(async move |cx| {
                    let handle = open_task.await.unwrap();
                    let any_win: gpui::AnyWindowHandle = handle.into();
                    let draw = |cx: &mut gpui::AsyncApp| {
                        let _ = cx.update_window(any_win, |_, window, cx| {
                            let _ = window.draw(cx);
                        });
                    };
                    let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                        let _ = cx.update_window(any_win, |_, window, cx| {
                            window.dispatch_event(ev, cx);
                        });
                    };

                    draw(cx);

                    // 1. Starts on 01_readme.md: Source/Preview toggle + Alt+C Copy HUD
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.siblings.current_path(), md_path.as_path());
                        assert!(!view.show_source);
                        assert!(!view.is_copied_active());
                    });
                    // Click Source button (toolbar right side, left of Copy/Fullscreen/Open)
                    dispatch(cx, mouse_down(MouseButton::Left, 600.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.show_source, "clicking Source button must toggle show_source");
                    });
                    draw(cx);
                    // Click Preview button to toggle back
                    dispatch(cx, mouse_down(MouseButton::Left, 600.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.show_source, "clicking Preview button must return to rendered view");
                    });

                    // Alt+C triggers Copy + Copied HUD
                    dispatch(cx, key_down_full("c", Some("c"), alt_mod()));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.is_copied_active(), "Alt+C must activate Copied HUD");
                        view.copied_until = None;
                    });
                    draw(cx);
                    // Copy toolbar button also activates Copied HUD
                    dispatch(cx, mouse_down(MouseButton::Left, 680.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.is_copied_active(), "Copy toolbar button must activate Copied HUD");
                    });

                    // 2. Down switches sibling to 02_data.csv; Source/Preview toggle works on CSV
                    dispatch(cx, key_down("down"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.siblings.current_path(), csv_path.as_path());
                        assert!(!view.show_source);
                    });
                    dispatch(cx, mouse_down(MouseButton::Left, 600.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.show_source, "CSV Source button must toggle show_source");
                    });
                    draw(cx);

                    // 3. Down switches sibling to 03_icon.svg; Source/Preview toggle works on SVG
                    dispatch(cx, key_down("down"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.siblings.current_path(), svg_path.as_path());
                        assert!(!view.show_source);
                    });
                    // SVG has Zoom controls to the right of Source button, so Source is around x=485
                    dispatch(cx, mouse_down(MouseButton::Left, 485.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.show_source, "SVG Source button must toggle show_source");
                    });
                    draw(cx);
                    // Back to SVG preview
                    dispatch(cx, mouse_down(MouseButton::Left, 600.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.show_source);
                    });

                    // 4. Down switches sibling to 04_multi.pdf; Left/Right & toolbar </> step pages
                    dispatch(cx, key_down("down"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.siblings.current_path(), pdf_path.as_path());
                        assert_eq!(view.pdf_page, 0);
                    });
                    dispatch(cx, key_down("right"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.pdf_page, 1, "Right arrow must advance PDF to page 2");
                    });
                    dispatch(cx, key_down("left"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.pdf_page, 0, "Left arrow must step PDF back to page 1");
                    });

                    // 5. +/-/0 zoom + drag-pan on PDF
                    dispatch(cx, key_down_char("+", "+"));
                    dispatch(cx, key_down_char("+", "+"));
                    dispatch(cx, key_down_char("+", "+"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.pan_zoom.zoom_percent > 150, "zoom must exceed 150%");
                        assert!(view.pan_zoom.can_pan(), "zoomed PDF must be pannable");
                    });
                    // Drag-pan inside viewport
                    dispatch(cx, mouse_down(MouseButton::Left, 450.0, 320.0));
                    dispatch(cx, mouse_move(Some(MouseButton::Left), 410.0, 280.0));
                    dispatch(cx, mouse_up(MouseButton::Left, 410.0, 280.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(
                            view.pan_zoom.pan_x.abs() > 1.0 || view.pan_zoom.pan_y.abs() > 1.0,
                            "dragging zoomed sheet must update pan offset"
                        );
                    });
                    // '-' steps zoom down; '0' resets zoom & pan
                    let zoom_before_minus =
                        handle.update(cx, |view, _, _| view.pan_zoom.zoom_percent).unwrap();
                    dispatch(cx, key_down_char("-", "-"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.pan_zoom.zoom_percent < zoom_before_minus);
                    });
                    dispatch(cx, key_down_char("0", "0"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.pan_zoom.zoom_percent, 100);
                        assert_eq!(view.pan_zoom.pan_x, 0.0);
                        assert_eq!(view.pan_zoom.pan_y, 0.0);
                    });

                    // Up switches back to 03_icon.svg
                    dispatch(cx, key_down("up"));
                    draw(cx);
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.siblings.current_path(), svg_path.as_path());
                    });

                    // 6. Escape layered dismissal: Open With -> Fullscreen -> Quit
                    dispatch(cx, key_down("f"));
                    let is_fs = cx
                        .update_window(any_win, |_, win, _| win.is_fullscreen())
                        .unwrap();
                    assert!(is_fs, "f key must enter fullscreen");
                    draw(cx);

                    // Open the Open With popover via chevron click
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.open_with_open, "chevron must open Open With popover");
                    });
                    draw(cx);

                    // 1st Escape: dismisses Open With only (remains fullscreen, does not quit)
                    dispatch(cx, key_down("escape"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "1st Escape must dismiss Open With");
                        assert_eq!(view.quit_requests, 0, "1st Escape must not quit");
                    });
                    let is_fs_after_1 = cx
                        .update_window(any_win, |_, win, _| win.is_fullscreen())
                        .unwrap();
                    assert!(is_fs_after_1, "1st Escape must keep fullscreen active");

                    // 2nd Escape: exits fullscreen (does not quit)
                    dispatch(cx, key_down("escape"));
                    let is_fs_after_2 = cx
                        .update_window(any_win, |_, win, _| win.is_fullscreen())
                        .unwrap();
                    assert!(!is_fs_after_2, "2nd Escape must exit fullscreen");
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.quit_requests, 0, "2nd Escape must not quit");
                    });

                    // 3rd Escape: quits cleanly
                    dispatch(cx, key_down("escape"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.quit_requests, 1, "3rd Escape must quit");
                    });

                    passed_app.set(true);
                })
                .detach();
            });

            let _ = std::fs::remove_dir_all(&dir);
            assert!(passed.get(), "headless state-machine test did not finish");
            assert_eq!(quit_count.get(), 1, "on_app_quit must fire once on final Escape");
        }

        #[test]
        fn open_with_popover_dismisses_on_toolbar_clicks_outside_click_escape_and_guards_keys() {
            let dir = make_temp_dir("open_with");
            let pdf_path = dir.join("01_multi.pdf");
            let md_path = dir.join("02_notes.md");
            write_two_page_pdf(&pdf_path);
            std::fs::write(&md_path, "# Notes\n\nBody text\n").unwrap();

            let platform = RenkuPlatform::new_headless_software(2);
            let passed = Rc::new(Cell::new(false));
            let passed_app = passed.clone();
            let quit_count = Rc::new(Cell::new(0usize));
            let quit_count_app = quit_count.clone();

            Application::with_platform(platform).run(move |cx| {
                let q = quit_count_app.clone();
                cx.on_app_quit(move |_| {
                    q.set(q.get() + 1);
                    async {}
                })
                .detach();

                let bounds = Bounds::centered(None, size(px(940.0), px(620.0)), cx);
                let init_path = pdf_path.clone();
                let open_task = cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        titlebar: None,
                        ..Default::default()
                    },
                    move |window, cx| {
                        let theme = HaikuTheme::light();
                        let catalog = Catalog::for_locale("en");
                        cx.new(|cx| {
                            QuickLookView::new(init_path, 0, false, catalog, theme, window, cx)
                        })
                    },
                );

                cx.spawn(async move |cx| {
                    let handle = open_task.await.unwrap();
                    let any_win: gpui::AnyWindowHandle = handle.into();
                    let draw = |cx: &mut gpui::AsyncApp| {
                        let _ = cx.update_window(any_win, |_, window, cx| {
                            let _ = window.draw(cx);
                        });
                    };
                    let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                        let _ = cx.update_window(any_win, |_, window, cx| {
                            window.dispatch_event(ev, cx);
                        });
                    };

                    draw(cx);

                    // Open popover via chevron
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.open_with_open);
                    });
                    draw(cx);

                    // While open_with_open is true, Space/Enter/Up/Down must NOT quit/open/switch
                    dispatch(cx, key_down("space"));
                    dispatch(cx, key_down("enter"));
                    dispatch(cx, key_down("down"));
                    dispatch(cx, key_down("up"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(
                            view.siblings.current_path(),
                            pdf_path.as_path(),
                            "Up/Down must NOT switch siblings while Open With popover is open"
                        );
                        assert!(view.open_with_open, "popover should stay open until Escape or click");
                        assert_eq!(
                            view.quit_requests, 0,
                            "Space/Enter must NOT quit/open while Open With popover is open"
                        );
                    });

                    // Clicking PDF '<' at page 0 (no-op page boundary) MUST still dismiss Open With
                    dispatch(cx, mouse_down(MouseButton::Left, 480.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "PDF '<' click must dismiss Open With");
                    });
                    draw(cx);

                    // Re-open and click PDF '>'
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 510.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.pdf_page, 1);
                        assert!(!view.open_with_open, "PDF '>' click must dismiss Open With");
                    });
                    draw(cx);

                    // Re-open and click Zoom '+'
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 625.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.pan_zoom.zoom_percent > 100);
                        assert!(!view.open_with_open, "Zoom '+' click must dismiss Open With");
                    });
                    draw(cx);

                    // Re-open and click Zoom '-'
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 545.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "Zoom '-' click must dismiss Open With");
                    });
                    draw(cx);

                    // Re-open and click Zoom '%'
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 585.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert_eq!(view.pan_zoom.zoom_percent, 100);
                        assert!(!view.open_with_open, "Zoom '%' click must dismiss Open With");
                    });
                    draw(cx);

                    // Switch to Markdown and verify Source button dismisses Open With
                    dispatch(cx, key_down("down"));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 600.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(view.show_source);
                        assert!(!view.open_with_open, "Source button click must dismiss Open With");
                    });
                    draw(cx);

                    // Re-open and verify Copy & Fullscreen dismiss Open With
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 680.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "Copy click must dismiss Open With");
                    });
                    draw(cx);

                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 765.0, 26.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "Fullscreen click must dismiss Open With");
                    });
                    draw(cx);

                    // Outside click in viewport dismisses Open With
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, mouse_down(MouseButton::Left, 200.0, 300.0));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "outside click must dismiss Open With");
                    });
                    draw(cx);

                    // Escape dismisses Open With
                    dispatch(cx, mouse_down(MouseButton::Left, 915.0, 26.0));
                    draw(cx);
                    dispatch(cx, key_down("escape"));
                    let _ = handle.update(cx, |view, _, _| {
                        assert!(!view.open_with_open, "Escape must dismiss Open With");
                    });

                    passed_app.set(true);
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });

            let _ = std::fs::remove_dir_all(&dir);
            assert!(passed.get(), "open_with popover test did not finish");
        }

        #[test]
        fn media_controls_playback_scrub_volume_shortcuts_and_hidpi_alignment() {
            let dir = make_temp_dir("media_controls");
            let wav_path = dir.join("track.wav");
            write_valid_wav(&wav_path);

            let duration_us: i64 = 120_000_000; // 2:00

            for &(plain_font_size, scale_label) in
                &[(12.0f32, "1.0x"), (18.0f32, "1.5x"), (24.0f32, "2.0x")]
            {
                let platform = RenkuPlatform::new_headless_software(2);
                let passed = Rc::new(Cell::new(false));
                let passed_app = passed.clone();
                let init_path = wav_path.clone();

                Application::with_platform(platform).run(move |cx| {
                    let bounds = Bounds::centered(None, size(px(940.0), px(620.0)), cx);
                    let open_task = cx.open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                            titlebar: None,
                            ..Default::default()
                        },
                        move |window, cx| {
                            let mut theme = HaikuTheme::light();
                            theme.plain_font_size = plain_font_size;
                            let catalog = Catalog::for_locale("en");
                            cx.new(|cx| {
                                let mut view = QuickLookView::new(
                                    init_path, 0, false, catalog, theme, window, cx,
                                );
                                // Attach host MediaSession stub so Play/Pause & poll_state work
                                view.media_session = Some(MediaSession::new_host_stub(
                                    MediaMetadata {
                                        has_audio: true,
                                        has_video: false,
                                        duration_us,
                                        audio_sample_rate: 44100,
                                        audio_channels: 2,
                                        codec_summary: "PCM".to_string(),
                                        ..MediaMetadata::default()
                                    },
                                ));
                                view.media_controls = MediaControlsState::new(duration_us);
                                view
                            })
                        },
                    );

                    cx.spawn(async move |cx| {
                        let handle = open_task.await.unwrap();
                        let any_win: gpui::AnyWindowHandle = handle.into();
                        let draw = |cx: &mut gpui::AsyncApp| {
                            let _ = cx.update_window(any_win, |_, window, cx| {
                                let _ = window.draw(cx);
                            });
                        };
                        let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                            let _ = cx.update_window(any_win, |_, window, cx| {
                                window.dispatch_event(ev, cx);
                            });
                        };

                        draw(cx);
                        // Ensure synthetic HiDPI font_size survives any initial
                        // window appearance callback in headless mode.
                        let _ = handle.update(cx, |view, _, _| {
                            view.theme.plain_font_size = plain_font_size;
                        });
                        draw(cx);

                        // Exact geometry of Audio stage in 940x620 window scaled by font_scale:
                        // Top chrome = toolbar_h + separator(2) + vp py(6) + bevel(1) + border(1)
                        // Bottom chrome = status_h + separator(2) + vp py(6) + bevel(1) + border(1)
                        let font_scale = (plain_font_size / 12.0).max(1.0);
                        let chrome = QuickLookChromeMetrics::for_scale(font_scale);
                        let vm = crate::media_ui::volume_capsule_metrics(font_scale);
                        let tm = crate::media_ui::transport_layout_metrics(font_scale);
                        let stage_top = chrome.toolbar_h + 10.0;
                        let stage_bottom = 620.0 - (chrome.status_h + 10.0);
                        let stage_left = 10.0f32;
                        let stage_w = 920.0f32;
                        let toolbar_cy = chrome.toolbar_h * 0.5;
                        let chevron_cx = 940.0 - 12.0 - chrome.chevron_btn_w * 0.5;
                        let vol_cy = stage_top + 14.0 + vm.capsule_h * 0.5;
                        let (vol_track_left, vol_track_w) =
                            volume_track_bounds(stage_left, stage_w, font_scale);
                        let speaker_cx = vol_track_left + vol_track_w + vm.gap + vm.speaker_btn_size * 0.5;
                        let trans_cy = stage_bottom - 16.0 - tm.transport_h * 0.5;
                        let pill_left = stage_left + crate::media_ui::TRANSPORT_SIDE_MARGIN;
                        let pill_w = stage_w - crate::media_ui::TRANSPORT_SIDE_MARGIN * 2.0;
                        let inner_left =
                            pill_left + crate::media_ui::TRANSPORT_BORDER + crate::media_ui::TRANSPORT_PAD_X;
                        let skip_back_cx = inner_left + tm.btn_w * 0.5;
                        let play_cx =
                            inner_left + tm.btn_w + crate::media_ui::TRANSPORT_GAP + tm.btn_w * 0.5;
                        let skip_fwd_cx = inner_left
                            + 2.0 * (tm.btn_w + crate::media_ui::TRANSPORT_GAP)
                            + tm.btn_w * 0.5;
                        let (true_scrub_left, true_scrub_w) =
                            timeline_track_bounds(stage_left, stage_w, font_scale);
                        let speed_center_x = pill_left + pill_w
                            - (crate::media_ui::TRANSPORT_BORDER + crate::media_ui::TRANSPORT_PAD_X)
                            - tm.speed_w * 0.5;

                        // 1. Click Play/Pause button
                        dispatch(cx, mouse_down(MouseButton::Left, play_cx, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(view.media_controls.playing, "{scale_label}: Play click must start playback");
                        });
                        draw(cx);
                        // 'k' and 'p' without modifiers toggle play/pause; Ctrl+P / Alt+K do NOT
                        dispatch(cx, key_down_full("p", Some("p"), ctrl_mod()));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                view.media_controls.playing,
                                "{scale_label}: Ctrl+P must NOT toggle playback"
                            );
                        });
                        dispatch(cx, key_down_full("k", Some("k"), alt_mod()));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                view.media_controls.playing,
                                "{scale_label}: Alt+K must NOT toggle playback"
                            );
                        });
                        dispatch(cx, key_down("k"));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(!view.media_controls.playing, "{scale_label}: k must pause");
                        });
                        dispatch(cx, key_down("p"));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(view.media_controls.playing, "{scale_label}: p must resume");
                        });

                        // 2. Click +15s and -15s buttons
                        dispatch(cx, mouse_down(MouseButton::Left, skip_fwd_cx, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert_eq!(view.media_controls.position_us, 15_000_000);
                        });
                        dispatch(cx, mouse_down(MouseButton::Left, skip_fwd_cx, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert_eq!(view.media_controls.position_us, 30_000_000);
                        });
                        dispatch(cx, mouse_down(MouseButton::Left, skip_back_cx, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert_eq!(view.media_controls.position_us, 15_000_000);
                        });

                        // 3. Speed cycle button: 1x -> 1.25x -> 1.5x -> 2x -> 0.5x -> 1x
                        for expected in ["1.25×", "1.5×", "2×", "0.5×", "1×"] {
                            dispatch(cx, mouse_down(MouseButton::Left, speed_center_x, trans_cy));
                            draw(cx);
                            let _ = handle.update(cx, |view, _, _| {
                                assert_eq!(
                                    view.media_controls.speed_label(),
                                    expected,
                                    "{scale_label}: speed cycle mismatch"
                                );
                            });
                        }

                        // 4. Mute via 'm' key, speaker icon, and !cmd_mod guard on Alt+M
                        dispatch(cx, key_down_full("m", Some("m"), alt_mod()));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(!view.media_controls.muted, "{scale_label}: Alt+M must NOT mute");
                        });
                        dispatch(cx, key_down("m"));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(view.media_controls.muted, "{scale_label}: m must mute");
                        });
                        dispatch(cx, mouse_down(MouseButton::Left, speaker_cx, vol_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(!view.media_controls.muted, "{scale_label}: speaker click must unmute");
                        });

                        // 5. Volume slider click & drag
                        dispatch(
                            cx,
                            mouse_down(MouseButton::Left, vol_track_left + vol_track_w * 0.5, vol_cy),
                        );
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                (view.media_controls.effective_volume() - 0.5).abs() < 0.03,
                                "{scale_label}: volume click at 50% got {}",
                                view.media_controls.effective_volume()
                            );
                        });
                        dispatch(
                            cx,
                            mouse_move(
                                Some(MouseButton::Left),
                                vol_track_left + vol_track_w * 0.75,
                                vol_cy,
                            ),
                        );
                        dispatch(
                            cx,
                            mouse_up(MouseButton::Left, vol_track_left + vol_track_w * 0.75, vol_cy),
                        );
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                (view.media_controls.effective_volume() - 0.75).abs() < 0.03,
                                "{scale_label}: volume drag to 75% got {}",
                                view.media_controls.effective_volume()
                            );
                        });

                        // 6. Media capsule clicks dismiss Open With popover (while clicks inside
                        // the occluding popover itself do NOT leak through to the volume capsule)
                        dispatch(cx, mouse_down(MouseButton::Left, chevron_cx, toolbar_cy));
                        draw(cx);
                        let _ = handle.update(cx, |view, _, _| assert!(view.open_with_open));
                        // Click inside Open With popover over the top of the volume capsule -> stays open
                        dispatch(
                            cx,
                            mouse_down(MouseButton::Left, 820.0, chrome.open_with_top + 25.0),
                        );
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                view.open_with_open,
                                "{scale_label}: clicking inside Open With popover must not dismiss or leak through"
                            );
                        });
                        // Click transport capsule background (just inside left padding, x=38)
                        dispatch(cx, mouse_down(MouseButton::Left, 38.0, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                !view.open_with_open,
                                "{scale_label}: transport capsule click must dismiss Open With"
                            );
                        });
                        draw(cx);
                        // Re-open and click transport Play/Pause button
                        dispatch(cx, mouse_down(MouseButton::Left, chevron_cx, toolbar_cy));
                        draw(cx);
                        dispatch(cx, mouse_down(MouseButton::Left, play_cx, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                !view.open_with_open,
                                "{scale_label}: transport Play/Pause click must dismiss Open With"
                            );
                        });
                        draw(cx);
                        // Re-open and click transport scrubber track
                        dispatch(cx, mouse_down(MouseButton::Left, chevron_cx, toolbar_cy));
                        draw(cx);
                        dispatch(
                            cx,
                            mouse_down(MouseButton::Left, true_scrub_left + 80.0, trans_cy),
                        );
                        dispatch(
                            cx,
                            mouse_up(MouseButton::Left, true_scrub_left + 80.0, trans_cy),
                        );
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(
                                !view.open_with_open,
                                "{scale_label}: transport scrubber click must dismiss Open With"
                            );
                        });
                        draw(cx);

                        // 7. Timeline scrubber hit-testing accuracy at 1.0x, 1.5x, AND 2.0x HiDPI!
                        for &(target_frac, label) in &[
                            (0.02f32, "left-edge"),
                            (0.25, "25%"),
                            (0.50, "50%"),
                            (0.95, "right-edge"),
                        ] {
                            let click_x = true_scrub_left + true_scrub_w * target_frac;
                            dispatch(cx, mouse_down(MouseButton::Left, click_x, trans_cy));
                            dispatch(cx, mouse_up(MouseButton::Left, click_x, trans_cy));
                            let _ = handle.update(cx, |view, _, _| {
                                let actual_frac = view.media_controls.progress_fraction();
                                assert!(
                                    (actual_frac - target_frac).abs() < 0.015,
                                    "{scale_label} scrubber {label}: clicked x={click_x:.1} (expected bounds left={true_scrub_left:.1}, w={true_scrub_w:.1}; actual view bounds={:?}) -> frac={actual_frac:.4}, expected={target_frac:.4}",
                                    view.media_scrub_bounds
                                );
                            });
                        }
                        // Drag scrubber from 20% to 80%
                        let drag_start = true_scrub_left + true_scrub_w * 0.20;
                        let drag_end = true_scrub_left + true_scrub_w * 0.80;
                        dispatch(cx, mouse_down(MouseButton::Left, drag_start, trans_cy));
                        dispatch(cx, mouse_move(Some(MouseButton::Left), drag_end, trans_cy));
                        dispatch(cx, mouse_up(MouseButton::Left, drag_end, trans_cy));
                        let _ = handle.update(cx, |view, _, _| {
                            let actual_frac = view.media_controls.progress_fraction();
                            assert!(
                                (actual_frac - 0.80).abs() < 0.015,
                                "{scale_label} scrubber drag to 80% got {actual_frac:.4}"
                            );
                        });

                        passed_app.set(true);
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                });

                assert!(passed.get(), "media controls test failed at {scale_label}");
            }

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn scrollbar_wheel_page_arrow_and_thumb_drag_on_long_documents() {
            let dir = make_temp_dir("scrollbar");
            let long_txt = dir.join("01_long.rs");
            let long_csv = dir.join("02_long.csv");
            let long_folder = dir.join("03_many_files");
            std::fs::create_dir_all(&long_folder).unwrap();

            let mut txt = String::new();
            for i in 1..=120 {
                txt.push_str(&format!("pub fn line_{i}() -> usize {{ {i} }}\n"));
            }
            std::fs::write(&long_txt, txt).unwrap();

            let mut csv = String::from("Index,Name,Value\n");
            for i in 1..=90 {
                csv.push_str(&format!("{i},Item_{i},{}\n", i * 10));
            }
            std::fs::write(&long_csv, csv).unwrap();

            for i in 1..=70 {
                std::fs::write(long_folder.join(format!("file_{i:03}.txt")), "x").unwrap();
            }

            for (path, label) in [
                (&long_txt, "long text"),
                (&long_csv, "long CSV"),
                (&long_folder, "long folder"),
            ] {
                let platform = RenkuPlatform::new_headless_software(2);
                let passed = Rc::new(Cell::new(false));
                let passed_app = passed.clone();
                let init_path = path.clone();

                Application::with_platform(platform).run(move |cx| {
                    let bounds = Bounds::centered(None, size(px(940.0), px(620.0)), cx);
                    let open_task = cx.open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                            titlebar: None,
                            ..Default::default()
                        },
                        move |window, cx| {
                            let theme = HaikuTheme::light();
                            let catalog = Catalog::for_locale("en");
                            cx.new(|cx| {
                                QuickLookView::new(init_path, 0, false, catalog, theme, window, cx)
                            })
                        },
                    );

                    cx.spawn(async move |cx| {
                        let handle = open_task.await.unwrap();
                        let any_win: gpui::AnyWindowHandle = handle.into();
                        let draw = |cx: &mut gpui::AsyncApp| {
                            let _ = cx.update_window(any_win, |_, window, cx| {
                                let _ = window.draw(cx);
                            });
                        };
                        let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                            let _ = cx.update_window(any_win, |_, window, cx| {
                                window.dispatch_event(ev, cx);
                            });
                        };

                        draw(cx);
                        let _ = handle.update(cx, |view, _, _| {
                            assert!(view.scrollbar.is_scrollable(), "{label}: must be scrollable");
                            assert_eq!(view.scrollbar.offset, 0);
                        });

                        // 1. Wheel scroll down then up
                        dispatch(cx, scroll_wheel(400.0, 300.0, -72.0));
                        let off_wheel = handle.update(cx, |view, _, _| view.scrollbar.offset).unwrap();
                        assert!(off_wheel > 0, "{label}: wheel scroll down must increase offset");
                        draw(cx);

                        // 2. Click lower scrollbar page track (scrollbar is at right edge x~923)
                        // Viewport y is [62..580]; lower page track around y=500
                        dispatch(cx, mouse_down(MouseButton::Left, 923.0, 500.0));
                        let off_page = handle.update(cx, |view, _, _| view.scrollbar.offset).unwrap();
                        assert!(
                            off_page > off_wheel,
                            "{label}: clicking lower scrollbar track must page down ({off_page} <= {off_wheel})"
                        );
                        draw(cx);

                        // 3. Thumb drag: reset to top with Home, then drag thumb downward
                        dispatch(cx, key_down("home"));
                        draw(cx);
                        let _ = handle.update(cx, |view, _, _| assert_eq!(view.scrollbar.offset, 0));
                        // Thumb starts right below top arrow(s): double_arrows=true -> 2*14=28 below y=62 => y~105
                        dispatch(cx, mouse_down(MouseButton::Left, 923.0, 105.0));
                        dispatch(cx, mouse_move(Some(MouseButton::Left), 923.0, 320.0));
                        dispatch(cx, mouse_up(MouseButton::Left, 923.0, 320.0));
                        let off_drag = handle.update(cx, |view, _, _| view.scrollbar.offset).unwrap();
                        assert!(
                            off_drag > 10,
                            "{label}: dragging scrollbar thumb must advance offset (got {off_drag})"
                        );

                        passed_app.set(true);
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                });

                assert!(passed.get(), "scrollbar test failed for {label}");
            }

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn markdown_vector_task_lists_and_localized_hidpi_chrome_render_cleanly() {
            use renku_quicklook::markdown::{ListMarker, MarkdownBlock};

            let dir = make_temp_dir("md_tasklist_hidpi");
            let md_path = dir.join("checklist.md");
            std::fs::write(
                &md_path,
                "# Checklist\n\n- [x] Ship vector checkboxes\n- [ ] Verify 18pt French UI\n- Plain bullet\n1. Ordered step\n",
            )
            .unwrap();

            let platform = RenkuPlatform::new_headless_software(2);
            let passed = Rc::new(Cell::new(false));
            let passed_app = passed.clone();
            let init_path = md_path.clone();

            Application::with_platform(platform).run(move |cx| {
                let bounds = Bounds::centered(None, size(px(1410.0), px(930.0)), cx);
                let open_task = cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        titlebar: None,
                        ..Default::default()
                    },
                    move |window, cx| {
                        let mut theme = HaikuTheme::dark();
                        theme.plain_font_size = 18.0;
                        let catalog = Catalog::for_locale("fr_FR.UTF-8");
                        cx.new(|cx| {
                            QuickLookView::new(init_path, 0, false, catalog, theme, window, cx)
                        })
                    },
                );

                cx.spawn(async move |cx| {
                    let handle = open_task.await.unwrap();
                    let any_win: gpui::AnyWindowHandle = handle.into();
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });

                    let _ = handle.update(cx, |view, _, _| {
                        view.theme.plain_font_size = 18.0;
                        assert_eq!(view.catalog.lang(), "fr");
                        let doc = view.document.as_deref().expect("markdown doc loaded");
                        let PreviewBody::Markdown { blocks, .. } = &doc.body else {
                            panic!("expected Markdown preview body");
                        };
                        assert!(blocks.iter().any(|b| matches!(
                            b,
                            MarkdownBlock::ListItem { marker: ListMarker::Task { checked: true }, .. }
                        )));
                        assert!(blocks.iter().any(|b| matches!(
                            b,
                            MarkdownBlock::ListItem { marker: ListMarker::Task { checked: false }, .. }
                        )));
                    });

                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });

                    passed_app.set(true);
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });

            let _ = std::fs::remove_dir_all(&dir);
            assert!(passed.get(), "markdown tasklist HiDPI headless test did not finish");
        }
    }
}
