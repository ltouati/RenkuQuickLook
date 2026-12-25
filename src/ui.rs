// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pixel-accurate RenkuOS Quick Look GPUI view built on `renku-kit`
//! (Haiku `BButton`, `BScrollBar`, `BBox`, `BSeparatorView`, `HaikuControlLook`,
//! live `B_COLORS_UPDATED` Light/Dark support, and live Tracker IPC polling).

use crate::media_ui::{
    render_audio_stage, render_transport_capsule, render_video_stage, render_volume_capsule,
    timeline_track_bounds, volume_track_bounds,
};
use gpui::{
    ClipboardItem, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render, RenderImage,
    ScrollDelta, ScrollEvent, Styled, Window, div, img, px, rgb, rgba,
};
use image::{Frame, RgbaImage};
use renku_kit::{
    B_DARKEN_2_TINT, B_DARKEN_3_TINT, ButtonStyle, HaikuTheme, IconCache, ScrollBarState,
    recessed_outer_frame, renku_badge, renku_button, renku_group_frame, renku_keycap,
    renku_separator, renku_vertical_scrollbar, tint_color,
};
use renku_quicklook::animated::frame_index_for_elapsed;
use renku_quicklook::bridge::{
    DecodedImage, SupportingApp, TrackerIpcEvent, TrackerIpcGuard, TrackerSelectionEchoFilter,
    copy_image_to_clipboard, list_supporting_apps, open_with_app, select_in_tracker,
    wait_for_tracker_ipc,
};
use renku_quicklook::format::{
    PanZoomState, SiblingList, format_iec_bytes, format_status_location, pdf_target_render_dim,
};
use renku_quicklook::i18n::Catalog;
use renku_quicklook::loader::{
    AsyncLoader, LOADING_REVEAL_DELAY, MAX_PREFETCH_BYTES, PrefetchCache, PrefetchKey,
    indeterminate_bar_offset, is_prefetch_eligible_path, should_reveal_loading_indicator,
};
use renku_quicklook::markdown::{InlineRun, InlineStyle, MarkdownBlock};
use renku_quicklook::media::{
    MediaControlsState, MediaKind, MediaSession, SKIP_INTERVAL_US, scrub_fraction,
};
use renku_quicklook::providers::{PreviewBody, PreviewDocument, PreviewOptions, QuickLookEngine};
use renku_quicklook::syntax::HighlightSpan;
use smallvec::smallvec;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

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
    engine: &QuickLookEngine,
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

pub struct QuickLookView {
    engine: Arc<QuickLookEngine>,
    loader: AsyncLoader<PreviewLoadRequest, PreviewLoadPayload>,
    async_loading: bool,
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
    pdf_rendered_dim: u32,
    pdf_page: usize,
    copied_until: Option<Instant>,
    open_with_open: bool,
    supporting_apps: Vec<SupportingApp>,
    scrollbar: ScrollBarState,
    last_track_travel: f32,
    focus_handle: FocusHandle,
    ipc_stop: Arc<AtomicBool>,
    ipc: TrackerIpcGuard,
    echo_filter: TrackerSelectionEchoFilter,
    applied_title: String,
    show_source: bool,
    anim_started_at: Instant,
    anim_frame_idx: usize,
    auto_play_media: bool,
    media_session: Option<MediaSession>,
    media_controls: MediaControlsState,
    media_video_frame: Option<(Arc<RenderImage>, u32, u32)>,
    media_cover_art: Option<Arc<RenderImage>>,
    media_scrub_bounds: (f32, f32),
    media_volume_bounds: (f32, f32),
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
        let engine = Arc::new(QuickLookEngine::default_renku());
        let worker_engine = Arc::clone(&engine);
        let (loader, load_rx) =
            AsyncLoader::new(move |req: PreviewLoadRequest, cancel: &AtomicBool| {
                execute_preview_load(&worker_engine, req, cancel)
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
                        } else if view.loader.active_generation() == output.generation {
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

        let ipc_stop = Arc::new(AtomicBool::new(false));
        let ipc = TrackerIpcGuard::install();

        // Event-driven Tracker IPC wakeup thread (0% CPU when idle; wakes GPUI
        // immediately whenever Tracker sends 'qltg', 'qlup', or B_REFS_RECEIVED).
        if cfg!(target_os = "haiku") && auto_play_media {
            let (tx, rx) = async_channel::bounded::<()>(1);
            let stop = Arc::clone(&ipc_stop);
            let _ = std::thread::Builder::new()
                .name("ql-ipc-wait".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        let woke = wait_for_tracker_ipc(250);
                        if woke < 0 {
                            break;
                        }
                        if woke > 0 {
                            let _ = tx.try_send(());
                        }
                    }
                });
            cx.spawn(async move |this, cx| {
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
            })
            .detach();
        }

        let mut view = Self {
            engine,
            loader,
            async_loading: auto_play_media,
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
            pdf_rendered_dim: pdf_target_render_dim(100),
            pdf_page: initial_page,
            copied_until: None,
            open_with_open: false,
            supporting_apps: Vec::new(),
            scrollbar: ScrollBarState::new(),
            last_track_travel: 240.0,
            focus_handle: cx.focus_handle(),
            ipc_stop,
            ipc,
            echo_filter: TrackerSelectionEchoFilter::default(),
            applied_title: String::new(),
            show_source: false,
            anim_started_at: Instant::now(),
            anim_frame_idx: 0,
            auto_play_media,
            media_session: None,
            media_controls: MediaControlsState::new(0),
            media_video_frame: None,
            media_cover_art: None,
            media_scrub_bounds: (200.0, 400.0),
            media_volume_bounds: (640.0, 108.0),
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
            self.loader.cancel_current();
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

        if !self.async_loading {
            let cancel = AtomicBool::new(false);
            let payload = execute_preview_load(&self.engine, req, &cancel);
            self.apply_load_payload(payload);
            return;
        }

        let req_gen = self.loader.submit(req);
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
    }

    fn enqueue_prefetch(&mut self, path: &Path, page: usize, render_dim: u32) {
        if !self.async_loading || !is_prefetch_eligible_path(path) {
            return;
        }
        let dark_mode = self.theme.is_dark();
        let Some(key) = PrefetchKey::from_path(path, page, dark_mode, render_dim) else {
            return;
        };
        if self.prefetch_cache.contains(&key) {
            return;
        }
        self.loader.submit_prefetch(PreviewLoadRequest {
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

    /// Silently queues idle prefetching for the next/previous PDF pages and
    /// adjacent static sibling files (never touching live audio/video sessions).
    fn schedule_idle_prefetch(&mut self) {
        if !self.async_loading {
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
        if !self.async_loading {
            let cancel = AtomicBool::new(false);
            let payload = execute_preview_load(&self.engine, req, &cancel);
            self.apply_load_payload(payload);
            return;
        }
        let _ = self.loader.submit(req);
    }

    fn apply_zoom_step(&mut self, delta_steps: i32) {
        let next = self.pan_zoom.step_zoom(delta_steps);
        if self.is_pdf_document() {
            let target_dim = pdf_target_render_dim(next);
            self.reload_pdf_for_zoom(target_dim);
        }
    }

    fn reset_zoom(&mut self) {
        self.pan_zoom.reset();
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
        self.loader.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        let path = self.siblings.current_path();
        if !open_with_app(app_sig, path) {
            let _ = Command::new("/bin/open").arg(path).spawn();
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
        if next_idx != self.anim_frame_idx
            && let Some(next_handle) = decoded_to_render_image(&frames[next_idx])
        {
            if let Some(prev) = self.rendered_image.replace(next_handle) {
                self.stale_images.push(prev);
            }
            self.anim_frame_idx = next_idx;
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

        if let Some(frame) = session.take_new_video_frame()
            && let Some(handle) = decoded_to_render_image(&frame)
            && let Some((old, _, _)) =
                self.media_video_frame.replace((handle, frame.width, frame.height))
        {
            self.stale_images.push(old);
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
            .unwrap_or_else(|| "Quick Look".to_string())
    }

    fn sync_window_title(&mut self, window: &mut Window) {
        let title = self.current_window_title();
        if title != self.applied_title {
            window.set_window_title(&title);
            self.applied_title = title;
        }
    }

    fn step_sibling(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = self.siblings.step(delta).to_path_buf();
        self.pan_zoom.reset();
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
        self.loader.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        cx.quit();
    }

    fn open_current(&mut self, cx: &mut Context<Self>) {
        // Cancel pending decode and stop inline media playback before handing off.
        self.loader.cancel_current();
        self.loading = None;
        self.media_session = None;
        renku_quicklook::media::shutdown_all_media();
        let path = self.siblings.current_path();
        let _ = Command::new("/bin/open").arg(path).spawn();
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
                    self.pan_zoom.reset();
                    self.start_load(&p, 0, cx);
                    cx.notify();
                }
                TrackerIpcEvent::UpdateSelection(p) => {
                    if self.echo_filter.consume_if_echo(&p) {
                        continue;
                    }
                    if p != self.siblings.current_path() {
                        self.siblings = SiblingList::from_path(&p);
                        self.pan_zoom.reset();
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
        match event.keystroke.key.as_str() {
            "space" => self.quit_cleanly(cx),
            "escape" => {
                if self.open_with_open {
                    self.open_with_open = false;
                    cx.notify();
                } else if window.is_fullscreen() {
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
            "k" | "p" => {
                if self.is_media_document() {
                    self.toggle_media_play();
                    cx.notify();
                }
            }
            "m" => {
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

    fn render_code_lines(
        &mut self,
        lines: &[Vec<HighlightSpan>],
        truncated: bool,
        vp_h: f32,
    ) -> gpui::Div {
        let m = self.theme.metrics();
        let line_h = (m.plain_font + 6.0).max(18.0);
        let visible = ((vp_h - 32.0) / line_h).floor().max(1.0) as usize;
        self.scrollbar.update_bounds(lines.len(), visible);

        let start = self.scrollbar.offset;
        let end = (start + self.scrollbar.visible_items).min(lines.len());
        let mut col = div()
            .size_full()
            .bg(rgb(self.theme.doc_bg))
            .font_family("Noto Sans Mono")
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .overflow_hidden();

        let gutter_fg = tint_color(self.theme.doc_text, 0.55);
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
                        .w(px(44.0))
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
                    .child(self.catalog.tr("Truncated at 64 KiB preview limit").to_string()),
            );
        }
        col
    }

    fn render_inline_runs(
        &self,
        runs: &[InlineRun],
        font_size: f32,
        base_color: u32,
        force_bold: bool,
    ) -> gpui::Div {
        let is_dark = self.theme.is_dark();
        let link_color = if is_dark { 0x6ca6e8 } else { 0x336698 };
        let muted_color = tint_color(base_color, 0.62);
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

            // Split into word tokens (preserving trailing whitespace) so GPUI wraps naturally.
            let mut token = String::new();
            for ch in run.text.chars() {
                token.push(ch);
                if ch.is_whitespace() {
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

    fn render_markdown_document(
        &mut self,
        blocks: &[MarkdownBlock],
        truncated: bool,
        vp_h: f32,
    ) -> gpui::Div {
        let m = self.theme.metrics();
        let is_dark = self.theme.is_dark();
        let visible_blocks = ((vp_h / 42.0).floor().max(3.0)) as usize;
        self.scrollbar.update_bounds(blocks.len(), visible_blocks);

        let start = self.scrollbar.offset.min(blocks.len());
        let rule_color = if is_dark { 0x3b3f47 } else { 0xd8dce2 };
        let code_bg = if is_dark { 0x24272e } else { 0xf6f8fa };
        let code_hdr_bg = if is_dark { 0x2d313a } else { 0xebeff4 };
        let code_border = if is_dark { 0x404652 } else { 0xd0d7de };
        let accent = if is_dark { 0x6ca6e8 } else { 0x336698 };
        let quote_bg = if is_dark { 0x252a32 } else { 0xf4f7fb };
        let quote_fg = tint_color(self.theme.doc_text, 0.72);
        let sub_fg = tint_color(self.theme.doc_text, 0.58);

        let mut col = div()
            .size_full()
            .bg(rgb(self.theme.doc_bg))
            .px(px(24.0))
            .py(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .overflow_hidden();

        for block in &blocks[start..] {
            match block {
                MarkdownBlock::Heading { level, runs } => {
                    let (sz, show_rule) = match *level {
                        1 => (m.heading_font + 6.0, true),
                        2 => (m.heading_font + 2.0, true),
                        3 => (m.plain_font + 2.5, false),
                        _ => (m.plain_font + 1.0, false),
                    };
                    let mut h = div()
                        .w_full()
                        .flex_shrink_0()
                        .pt(px(if *level == 1 { 0.0 } else { 4.0 }))
                        .child(self.render_inline_runs(runs, sz, self.theme.doc_text, true));
                    if show_rule {
                        h = h
                            .pb(px(5.0))
                            .border_b_1()
                            .border_color(rgb(rule_color));
                    }
                    col = col.child(h);
                }
                MarkdownBlock::Paragraph { runs } => {
                    col = col.child(div().w_full().flex_shrink_0().child(
                        self.render_inline_runs(runs, m.plain_font + 0.5, self.theme.doc_text, false),
                    ));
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
                    let indent = 6.0 + f32::from(*depth) * 18.0;
                    col = col.child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .pl(px(indent))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .min_w(px(14.0))
                                    .text_size(px(m.plain_font + 0.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(accent))
                                    .child(marker.clone()),
                            )
                            .child(div().flex_1().child(self.render_inline_runs(
                                runs,
                                m.plain_font + 0.5,
                                self.theme.doc_text,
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
                                    .child(self.render_inline_runs(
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
                                    .text_color(rgb(self.theme.doc_text))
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
                                    .text_color(rgb(self.theme.doc_text))
                                    .child(cell.clone()),
                            );
                        }
                        tbl = tbl.child(body_row);
                    }
                    col = col.child(tbl);
                }
                MarkdownBlock::ThematicBreak => {
                    col = col.child(div().w_full().flex_shrink_0().py(px(4.0)).child(
                        renku_separator(&self.theme),
                    ));
                }
            }
        }

        if truncated {
            col = col.child(
                div()
                    .mt(px(4.0))
                    .text_size(px(m.sub_font))
                    .text_color(rgb(sub_fg))
                    .child(self.catalog.tr("Truncated at 64 KiB preview limit").to_string()),
            );
        }
        col
    }

    fn render_table_document(
        &mut self,
        headers: &[String],
        rows: &[Vec<String>],
        numeric_cols: &[bool],
        truncated: bool,
        vp_h: f32,
    ) -> gpui::Div {
        let m = self.theme.metrics();
        let is_dark = self.theme.is_dark();
        let row_h = (m.plain_font + 12.0).max(24.0);
        let hdr_h = (m.plain_font + 14.0).max(26.0);
        let visible = ((vp_h - hdr_h - 16.0) / row_h).floor().max(1.0) as usize;
        self.scrollbar.update_bounds(rows.len(), visible);

        let start = self.scrollbar.offset.min(rows.len());
        let end = (start + self.scrollbar.visible_items).min(rows.len());
        let hdr_bg = if is_dark { 0x2c3039 } else { 0xeceff4 };
        let zebra_bg = if is_dark { 0x23262d } else { 0xf7f9fb };
        let grid_line = if is_dark { 0x383d47 } else { 0xd8dce2 };
        let muted_fg = tint_color(self.theme.doc_text, 0.58);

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
                    .w(px(40.0))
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
                .min_w(px(60.0))
                .h_full()
                .px(px(10.0))
                .flex()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_weight(gpui::FontWeight::BOLD)
                .text_size(px(m.plain_font))
                .text_color(rgb(self.theme.doc_text));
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
            .bg(rgb(self.theme.doc_bg))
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
                    .w(px(40.0))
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
                    .min_w(px(60.0))
                    .h_full()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(m.plain_font))
                    .text_color(rgb(self.theme.doc_text));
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
                    .child(self.catalog.tr("Truncated at 64 KiB preview limit").to_string()),
            );
        }
        col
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
        let scale = fit * (self.pan_zoom.zoom_percent as f32 / 100.0);
        let draw_w = ((img_w as f32) * scale).max(32.0);
        let draw_h = ((img_h as f32) * scale).max(32.0);

        self.scrollbar.update_bounds(0, 1);
        self.pan_zoom
            .update_bounds(draw_w + 24.0, draw_h + 24.0, inner_w, inner_h);

        let mut sheet = div()
            .flex_shrink_0()
            .bg(rgb(sheet_bg))
            .border_1()
            .border_color(rgb(border_col))
            .child(img(handle).w(px(draw_w)).h(px(draw_h)));

        if self.pan_zoom.can_pan() {
            sheet = sheet
                .left(px(self.pan_zoom.pan_x))
                .top(px(self.pan_zoom.pan_y));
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
            .absolute()
            .top(px(48.0))
            .right(px(12.0))
            .min_w(px(210.0))
            .max_w(px(280.0))
            .bg(rgb(menu_bg))
            .border_1()
            .border_color(rgb(border_col))
            .rounded(px(3.0))
            .shadow_md()
            .py(px(4.0))
            .flex()
            .flex_col()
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
        menu
    }

    fn render_loading_stage(&mut self, loading_path: &Path, started_at: Instant) -> gpui::Div {
        self.scrollbar.update_bounds(0, 1);
        let m = self.theme.metrics();
        let is_dark = self.theme.is_dark();
        let mat_bg = if is_dark {
            tint_color(self.theme.panel_bg, 1.18)
        } else {
            0xeaeaea
        };
        let track_bg = if is_dark {
            tint_color(self.theme.panel_bg, 1.32)
        } else {
            self.theme.doc_bg
        };
        let track_border = if is_dark {
            tint_color(self.theme.panel_bg, 0.72)
        } else {
            tint_color(self.theme.panel_bg, B_DARKEN_2_TINT)
        };
        let file_name = loading_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| loading_path.display().to_string());
        let icon = self.icons.get_or_load(loading_path, 48);

        const TRACK_W: f32 = 220.0;
        const TRACK_H: f32 = 12.0;
        const BAR_W: f32 = 72.0;
        let inner_w = TRACK_W - 2.0;
        let inner_h = TRACK_H - 2.0;
        let offset = indeterminate_bar_offset(started_at.elapsed().as_secs_f32(), inner_w, BAR_W);

        // Authentic Haiku recessed indeterminate status bar with subtle top specular sheen.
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
                    .bg(rgb(self.theme.control_highlight))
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
            .px(px(24.0))
            .child(render_icon_slot(
                icon,
                48.0,
                self.theme.control_highlight,
                "QL",
            ))
            .child(
                div()
                    .max_w(px(480.0))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_size(px(m.heading_font))
                    .text_color(rgb(self.theme.panel_text))
                    .child(file_name),
            )
            .child(progress_track)
            .child(
                div()
                    .text_size(px(m.sub_font))
                    .text_color(rgb(muted_panel_text(&self.theme)))
                    .child(self.catalog.tr("Loading…").to_string()),
            )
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

        if show_loading
            && let Some((loading_path, started_at)) =
                self.loading.as_ref().map(|l| (l.path.clone(), l.started_at))
        {
            let loading_inner = div()
                .size_full()
                .border_1()
                .border_color(rgb(border_col))
                .child(self.render_loading_stage(&loading_path, started_at));
            return div()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .overflow_hidden()
                .px(px(8.0))
                .py(px(6.0))
                .bg(rgb(self.theme.panel_bg))
                .child(recessed_outer_frame(&self.theme, true, loading_inner));
        }

        let Some(doc) = self.document.clone() else {
            self.scrollbar.update_bounds(0, 1);
            // During the initial 60 ms grace window before the first decode finishes,
            // keep a calm recessed mat rather than flashing "Unable to preview file".
            if self.loading.is_some() {
                let blank_inner = div()
                    .size_full()
                    .border_1()
                    .border_color(rgb(border_col))
                    .bg(rgb(mat_bg));
                return div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .overflow_hidden()
                    .px(px(8.0))
                    .py(px(6.0))
                    .bg(rgb(self.theme.panel_bg))
                    .child(recessed_outer_frame(&self.theme, true, blank_inner));
            }
            return div()
                .flex_1()
                .w_full()
                .bg(rgb(mat_bg))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(m.plain_font))
                .text_color(rgb(tint_color(self.theme.panel_text, 0.6)))
                .child(self.catalog.tr("Unable to preview file").to_string());
        };

        let content_el: gpui::Div = match &doc.body {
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
                    self.render_code_lines(source_lines, *truncated, vp_h)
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
                    self.render_code_lines(source_lines, *truncated, vp_h)
                } else {
                    self.render_table_document(headers, rows, numeric_cols, *truncated, vp_h)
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
                    self.scrollbar.update_bounds(0, 1);
                    let icon = self.icons.get_or_load(&doc.path, 48);
                    let mut sheet = div()
                        .w(px(460.0))
                        .bg(rgb(self.theme.doc_bg))
                        .border_1()
                        .border_color(rgb(border_col))
                        .p(px(22.0))
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(12.0))
                                .child(render_icon_slot(icon, 48.0, self.theme.control_highlight, "PDF"))
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(px(m.heading_font))
                                                .text_color(rgb(self.theme.doc_text))
                                                .child(doc.file_name.clone()),
                                        )
                                        .child(renku_badge(
                                            &self.theme,
                                            format!(
                                                "{} {} {} {}",
                                                self.catalog.tr("Page"),
                                                page + 1,
                                                self.catalog.tr("of"),
                                                (*total_pages).max(1)
                                            ),
                                        )),
                                ),
                        )
                        .child(renku_separator(&self.theme));
                    for line in summary_lines {
                        sheet = sheet.child(
                            div()
                                .text_size(px(m.plain_font))
                                .text_color(rgb(self.theme.doc_text))
                                .child(self.catalog.tr(line).to_string()),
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
            }
            PreviewBody::Text {
                lines, truncated, ..
            } => self.render_code_lines(lines, *truncated, vp_h),
            PreviewBody::Markdown {
                blocks,
                source_lines,
                truncated,
                ..
            } => {
                if self.show_source {
                    self.render_code_lines(source_lines, *truncated, vp_h)
                } else {
                    self.render_markdown_document(blocks, *truncated, vp_h)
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
                self.media_volume_bounds = volume_track_bounds(stage_left, stage_w);
                self.media_scrub_bounds = timeline_track_bounds(stage_left, stage_w);
                let scrub_w = self.media_scrub_bounds.1;

                let volume_capsule = render_volume_capsule(
                    &self.media_controls,
                    cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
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
                        this.toggle_media_mute();
                        cx.notify();
                    }),
                );

                let transport_capsule = render_transport_capsule(
                    &self.media_controls,
                    scrub_w,
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.skip_media_by(-SKIP_INTERVAL_US);
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.toggle_media_play();
                        cx.notify();
                    }),
                    cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
                        this.skip_media_by(SKIP_INTERVAL_US);
                        cx.notify();
                    }),
                    cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                        cx.stop_propagation();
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
                                n if n > 2 => format!("{n} ch"),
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
                        self.media_video_frame.clone(),
                        stage_w,
                        stage_h,
                        self.catalog.tr("Playback unavailable"),
                        cx.listener(|this, _ev: &MouseDownEvent, _win, cx| {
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
            } => {
                let row_h = m.plain_font + 14.0;
                let visible = ((vp_h - 20.0) / row_h).floor().max(1.0) as usize;
                self.scrollbar.update_bounds(sample_entries.len(), visible);

                let start = self.scrollbar.offset;
                let end = (start + self.scrollbar.visible_items).min(sample_entries.len());
                let divider = if self.theme.is_dark() {
                    tint_color(self.theme.doc_bg, 0.85)
                } else {
                    tint_color(self.theme.doc_bg, 1.07)
                };
                let mut col = div()
                    .size_full()
                    .bg(rgb(self.theme.doc_bg))
                    .flex()
                    .flex_col()
                    .overflow_hidden();
                for (name, is_dir, sz) in &sample_entries[start..end] {
                    col = col.child(
                        div()
                            .w_full()
                            .h(px(row_h))
                            .px(px(14.0))
                            .border_b_1()
                            .border_color(rgb(divider))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_size(px(m.plain_font))
                                    .text_color(rgb(self.theme.doc_text))
                                    .child(if *is_dir {
                                        format!("{name}/")
                                    } else {
                                        name.clone()
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(m.sub_font))
                                    .text_color(rgb(tint_color(self.theme.doc_text, 0.58)))
                                    .child(self.catalog.tr(sz).to_string()),
                            ),
                    );
                }
                col
            }
            PreviewBody::Metadata { details, bfs_attrs } => {
                self.scrollbar.update_bounds(0, 1);
                let icon = self.icons.get_or_load(&doc.path, 48);
                let mut det_rows = div().w_full().p(px(12.0)).flex().flex_col().gap(px(5.0));
                for (k, v) in details {
                    det_rows = det_rows.child(metadata_row(&self.theme, self.catalog.tr(k), v));
                }
                let mut attr_rows = div().w_full().p(px(12.0)).flex().flex_col().gap(px(4.0));
                if bfs_attrs.is_empty() {
                    attr_rows = attr_rows.child(
                        div()
                            .text_size(px(m.sub_font))
                            .text_color(rgb(tint_color(self.theme.panel_text, 0.6)))
                            .child(self.catalog.tr("No BFS attributes").to_string()),
                    );
                } else {
                    for (k, v) in bfs_attrs.iter().take(8) {
                        attr_rows = attr_rows.child(metadata_row(&self.theme, k, v));
                    }
                }
                div()
                    .size_full()
                    .bg(rgb(self.theme.panel_bg))
                    .p(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(14.0))
                            .child(render_icon_slot(icon, 48.0, self.theme.control_highlight, "FILE"))
                            .child(
                                div()
                                    .text_size(px(m.heading_font))
                                    .text_color(rgb(self.theme.panel_text))
                                    .child(doc.file_name.clone()),
                            ),
                    )
                    .child(div().w_full().child(renku_group_frame(&self.theme, det_rows)))
                    .child(
                        div()
                            .text_size(px(m.sub_font))
                            .text_color(rgb(tint_color(self.theme.panel_text, 0.65)))
                            .child(self.catalog.tr("BFS Attributes").to_string()),
                    )
                    .child(div().w_full().child(renku_group_frame(&self.theme, attr_rows)))
            }
        };

        let mut scroll_inner = div()
            .size_full()
            .flex()
            .flex_row()
            .border_1()
            .border_color(rgb(border_col))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(div().flex_1().h_full().overflow_hidden().child(content_el));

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
                        this.scrollbar.scroll_by(delta);
                        cx.notify();
                    });
                },
                move |delta, _win, app| {
                    entity_page.update(app, |this, cx| {
                        this.scrollbar.scroll_by(delta);
                        cx.notify();
                    });
                },
                cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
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

fn decoded_to_render_image(decoded: &DecodedImage) -> Option<Arc<RenderImage>> {
    let img = RgbaImage::from_raw(decoded.width, decoded.height, decoded.bgra.clone())?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(img)])))
}

fn render_icon_slot(
    handle: Option<Arc<RenderImage>>,
    size_px: f32,
    fallback_bg: u32,
    fallback_text: &'static str,
) -> gpui::Div {
    if let Some(h) = handle {
        div()
            .w(px(size_px))
            .h(px(size_px))
            .flex()
            .items_center()
            .justify_center()
            .child(img(h).w(px(size_px)).h(px(size_px)))
    } else {
        div()
            .w(px(size_px))
            .h(px(size_px))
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

fn metadata_row(theme: &HaikuTheme, key: &str, value: &str) -> gpui::Div {
    let m = theme.metrics();
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(
            div()
                .w(px(140.0))
                .whitespace_nowrap()
                .text_size(px(m.sub_font))
                .text_color(rgb(tint_color(theme.panel_text, 0.62)))
                .child(key.to_string()),
        )
        .child(
            div()
                .flex_1()
                .whitespace_nowrap()
                .overflow_hidden()
                .text_size(px(m.plain_font))
                .text_color(rgb(theme.panel_text))
                .child(value.to_string()),
        )
}

impl Drop for QuickLookView {
    fn drop(&mut self) {
        self.ipc_stop.store(true, Ordering::Release);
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
        self.sync_window_title(window);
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
        let vp_size = window.viewport_size();
        let vp_w = f32::from(vp_size.width).max(320.0);
        let vp_h = (f32::from(vp_size.height) - 96.0).max(160.0);

        let cur_path = self.siblings.current_path().to_path_buf();
        let toolbar_icon = self.icons.get_or_load(&cur_path, 24);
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
                        28.0,
                        div().child("<"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.step_pdf_page(-1, cx);
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        28.0,
                        div().child(">"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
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
                        28.0,
                        div().child("-"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.apply_zoom_step(-1);
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        50.0,
                        div().child(format!("{}%", self.pan_zoom.zoom_percent)),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
                            this.reset_zoom();
                            cx.notify();
                        }),
                    ))
                    .child(render_compact_tool_button(
                        &self.theme,
                        28.0,
                        div().child("+"),
                        cx.listener(|this, _ev, _win, cx| {
                            cx.stop_propagation();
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
                    .h(px(18.0))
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
                        26.0,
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
            .bg(rgb(self.theme.panel_bg))
            .flex()
            .flex_col()
            // Authentic Haiku Toolbar with generous vertical padding for Default button bezel
            .child(
                div()
                    .w_full()
                    .h(px(52.0))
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
                                24.0,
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
                    .h(px(30.0))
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
                                    .child(renku_keycap(&self.theme, "Left/Right"))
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
                                    .child(renku_keycap(&self.theme, "Up/Down"))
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
                                    .child(renku_keycap(&self.theme, "Space"))
                                    .child(
                                        div()
                                            .text_size(px(m.sub_font))
                                            .text_color(rgb(self.theme.panel_text))
                                            .child(self.catalog.tr("Close").to_string()),
                                    ),
                            )
                    }),
            );
        if let Some(menu) = open_with_overlay {
            root = root.child(menu);
        }
        root
    }
}

/// Theme-aware secondary panel text color (blends cleanly toward `panel_bg`
/// in both Light and Dark themes rather than brightening in Dark mode).
fn muted_panel_text(theme: &HaikuTheme) -> u32 {
    let blend = |fg: u32, bg: u32, shift: u32| -> u32 {
        let a = ((fg >> shift) & 0xff) as f32;
        let b = ((bg >> shift) & 0xff) as f32;
        (a + (b - a) * 0.36).round().clamp(0.0, 255.0) as u32
    };
    (blend(theme.panel_text, theme.panel_bg, 16) << 16)
        | (blend(theme.panel_text, theme.panel_bg, 8) << 8)
        | blend(theme.panel_text, theme.panel_bg, 0)
}

fn render_compact_tool_button<F>(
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
fn render_down_chevron(color: u32) -> gpui::Div {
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
    fn animation_frame_policy_only_ticks_during_active_media_animation_or_loading() {
        assert!(!should_request_animation_frame(false, false, false, false));
        assert!(!should_request_animation_frame(false, true, false, false));
        assert!(!should_request_animation_frame(true, false, false, false));
        assert!(should_request_animation_frame(true, true, false, false));
        assert!(should_request_animation_frame(false, false, true, false));
        assert!(should_request_animation_frame(false, false, false, true));
        assert!(should_request_animation_frame(true, false, false, true));
    }
}
