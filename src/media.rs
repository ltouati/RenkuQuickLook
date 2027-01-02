// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native RenkuOS Media Kit (`BMediaFile` / `BMediaTrack` / `BSoundPlayer`)
//! audio & video playback controller, timestamp formatting, playback controls
//! state machine, and pure-Rust embedded cover-art extractor (ID3v2 / FLAC).

use crate::bridge::DecodedImage;
use image::{ImageReader, Limits};
use renku_kit::fast_image::{
    FastDecodeLimits, FastJpegOutcome, PixelOrder, fit_within_bounds, resize_4ch_bilinear,
    swap_rb_4ch_in_place, try_decode_jpeg_fit,
};
use std::io::{Cursor, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

/// Maximum video frame edge length decoded for Quick Look playback (`1024×576` for 16:9).
pub const MAX_VIDEO_FRAME_DIM: u32 = 1024;
/// Maximum embedded album cover edge length (`512×512`).
pub const MAX_COVER_ART_DIM: u32 = 512;
/// Maximum raw source dimensions allowed for embedded cover-art decoding.
const MAX_COVER_SOURCE_DIM: u32 = 4096;
const MAX_COVER_SOURCE_PIXELS: u64 = 8_000_000;
const MAX_COVER_DECODE_ALLOC_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum bytes scanned for embedded ID3v2 / FLAC cover art (4 MiB).
const MAX_COVER_SCAN_BYTES: usize = 4 * 1024 * 1024;
/// Standard skip interval in microseconds (15 seconds).
pub const SKIP_INTERVAL_US: i64 = 15_000_000;

const SPEED_STEPS: &[f32] = &[1.0, 1.25, 1.5, 2.0, 0.5];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
}

#[derive(Debug, Clone, Default)]
pub struct MediaMetadata {
    pub has_video: bool,
    pub has_audio: bool,
    pub duration_us: i64,
    pub video_width: u32,
    pub video_height: u32,
    pub video_fps: f32,
    pub audio_sample_rate: u32,
    pub audio_channels: u32,
    pub codec_summary: String,
    pub title: Option<String>,
    pub artist: Option<String>,
}

impl MediaMetadata {
    pub fn kind(&self, fallback_is_video: bool) -> MediaKind {
        if self.has_video {
            MediaKind::Video
        } else if self.has_audio {
            MediaKind::Audio
        } else if fallback_is_video {
            MediaKind::Video
        } else {
            MediaKind::Audio
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MediaPlaybackSnapshot {
    pub position_us: i64,
    pub duration_us: i64,
    pub playing: bool,
    pub finished: bool,
    pub volume: f32,
    pub rate: f32,
    pub frame_generation: u64,
    pub frame_width: u32,
    pub frame_height: u32,
}

#[derive(Debug, Clone)]
pub struct MediaControlsState {
    pub duration_us: i64,
    pub position_us: i64,
    pub playing: bool,
    pub finished: bool,
    pub volume: f32,
    pub muted: bool,
    last_nonzero_volume: f32,
    speed_index: usize,
    pub scrubbing_timeline: bool,
    pub dragging_volume: bool,
}

impl MediaControlsState {
    pub fn new(duration_us: i64) -> Self {
        Self {
            duration_us: duration_us.max(0),
            position_us: 0,
            playing: false,
            finished: false,
            volume: 1.0,
            muted: false,
            last_nonzero_volume: 1.0,
            speed_index: 0,
            scrubbing_timeline: false,
            dragging_volume: false,
        }
    }

    pub fn effective_volume(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume.clamp(0.0, 1.0)
        }
    }

    pub fn set_volume(&mut self, v: f32) {
        let clamped = if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 };
        self.volume = clamped;
        if clamped > 0.005 {
            self.muted = false;
            self.last_nonzero_volume = clamped;
        } else {
            self.muted = true;
        }
    }

    pub fn toggle_mute(&mut self) -> f32 {
        if self.muted || self.volume <= 0.005 {
            self.muted = false;
            self.volume = self.last_nonzero_volume.clamp(0.1, 1.0);
        } else {
            self.last_nonzero_volume = self.volume.clamp(0.1, 1.0);
            self.muted = true;
        }
        self.effective_volume()
    }

    pub fn speed_rate(&self) -> f32 {
        SPEED_STEPS[self.speed_index % SPEED_STEPS.len()]
    }

    pub fn speed_label(&self) -> &'static str {
        match self.speed_index % SPEED_STEPS.len() {
            0 => "1×",
            1 => "1.25×",
            2 => "1.5×",
            3 => "2×",
            4 => "0.5×",
            _ => "1×",
        }
    }

    pub fn is_default_speed(&self) -> bool {
        self.speed_index == 0
    }

    pub fn cycle_speed(&mut self) -> f32 {
        self.speed_index = (self.speed_index + 1) % SPEED_STEPS.len();
        self.speed_rate()
    }

    pub fn skip_target_us(&self, current_us: i64, delta_us: i64) -> i64 {
        let dur = self.duration_us.max(0);
        current_us.saturating_add(delta_us).clamp(0, dur)
    }

    pub fn progress_fraction(&self) -> f32 {
        if self.duration_us <= 0 {
            return 0.0;
        }
        (self.position_us.clamp(0, self.duration_us) as f64 / self.duration_us as f64) as f32
    }
}

/// Maps a pointer x-coordinate onto `[0.0, 1.0]` across `[bar_left, bar_left + bar_width]`.
pub fn scrub_fraction(pointer_x: f32, bar_left: f32, bar_width: f32) -> f32 {
    if !pointer_x.is_finite() || !bar_left.is_finite() || !bar_width.is_finite() || bar_width <= 0.0
    {
        return 0.0;
    }
    ((pointer_x - bar_left) / bar_width).clamp(0.0, 1.0)
}

/// Formats microseconds as `MM:SS` (or `H:MM:SS` when >= 1 hour), matching the transport bar.
pub fn format_media_timestamp(us: i64) -> String {
    let total_secs = (us.max(0) / 1_000_000) as u64;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Formats microseconds as compact `M:SS` (or `H:MM:SS`), matching `Duration : 0:02`.
pub fn format_short_duration(us: i64) -> String {
    let total_secs = (us.max(0) / 1_000_000) as u64;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Extracts embedded album artwork from an MP3 (ID3v2 `APIC`) or FLAC (`PICTURE`) file.
pub fn extract_embedded_cover_art(path: &Path) -> Option<DecodedImage> {
    let mut file = crate::bridge::open_regular_file_nonblocking(path)?;
    let mut buf = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_COVER_SCAN_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    extract_embedded_cover_art_from_bytes(&buf)
}

pub fn extract_embedded_cover_art_from_bytes(data: &[u8]) -> Option<DecodedImage> {
    let raw_img = extract_id3v2_apic(data).or_else(|| extract_flac_picture(data))?;
    if raw_img.is_empty() || raw_img.len() > MAX_COVER_SCAN_BYTES {
        return None;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let fast_limits = FastDecodeLimits {
            max_width: MAX_COVER_SOURCE_DIM,
            max_height: MAX_COVER_SOURCE_DIM,
            max_pixels: MAX_COVER_SOURCE_PIXELS,
            max_alloc_bytes: MAX_COVER_DECODE_ALLOC_BYTES,
        };
        match try_decode_jpeg_fit(
            raw_img,
            MAX_COVER_ART_DIM,
            MAX_COVER_ART_DIM,
            PixelOrder::Bgra,
            fast_limits,
        ) {
            FastJpegOutcome::Decoded(fast) => {
                return Some(DecodedImage {
                    width: fast.width,
                    height: fast.height,
                    bgra: fast.pixels,
                    translator_name: "Embedded Artwork".to_string(),
                });
            }
            FastJpegOutcome::RejectedLimit => return None,
            FastJpegOutcome::NotJpeg
            | FastJpegOutcome::UnsupportedVariant
            | FastJpegOutcome::DecodeError => {}
        }

        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_COVER_SOURCE_DIM);
        limits.max_image_height = Some(MAX_COVER_SOURCE_DIM);
        limits.max_alloc = Some(MAX_COVER_DECODE_ALLOC_BYTES);

        let mut reader = ImageReader::new(Cursor::new(raw_img))
            .with_guessed_format()
            .ok()?;
        reader.limits(limits);
        let (sw, sh) = reader.into_dimensions().ok()?;
        if sw == 0
            || sh == 0
            || sw > MAX_COVER_SOURCE_DIM
            || sh > MAX_COVER_SOURCE_DIM
            || u64::from(sw).saturating_mul(u64::from(sh)) > MAX_COVER_SOURCE_PIXELS
        {
            return None;
        }
        let mut reader = ImageReader::new(Cursor::new(raw_img))
            .with_guessed_format()
            .ok()?;
        let mut limits2 = Limits::default();
        limits2.max_image_width = Some(MAX_COVER_SOURCE_DIM);
        limits2.max_image_height = Some(MAX_COVER_SOURCE_DIM);
        limits2.max_alloc = Some(MAX_COVER_DECODE_ALLOC_BYTES);
        reader.limits(limits2);
        let dyn_img = reader.decode().ok()?;
        let (rw, rh) = (dyn_img.width(), dyn_img.height());
        if rw == 0 || rh == 0 {
            return None;
        }
        let (width, height) = fit_within_bounds(rw, rh, MAX_COVER_ART_DIM, MAX_COVER_ART_DIM);
        let full_rgba_bytes = u64::from(rw).checked_mul(u64::from(rh))?.checked_mul(4)?;
        let (out_w, out_h, mut bgra) = if !matches!(dyn_img, image::DynamicImage::ImageRgba8(_))
            && full_rgba_bytes > MAX_COVER_DECODE_ALLOC_BYTES
            && (width != rw || height != rh)
        {
            let resized = dyn_img.thumbnail(MAX_COVER_ART_DIM, MAX_COVER_ART_DIM);
            let rgba = resized.into_rgba8();
            let (tw, th) = rgba.dimensions();
            (tw, th, rgba.into_raw())
        } else {
            let rgba = dyn_img.into_rgba8();
            let buf = if width != rw || height != rh {
                resize_4ch_bilinear(rgba.as_raw(), rw, rh, width, height, false)?
            } else {
                rgba.into_raw()
            };
            (width, height, buf)
        };
        if out_w == 0 || out_h == 0 {
            return None;
        }
        swap_rb_4ch_in_place(&mut bgra);
        Some(DecodedImage {
            width: out_w,
            height: out_h,
            bgra,
            translator_name: "Embedded Artwork".to_string(),
        })
    }))
    .ok()
    .flatten()
}

fn decode_syncsafe_u32(b: [u8; 4]) -> usize {
    (((b[0] & 0x7F) as usize) << 21)
        | (((b[1] & 0x7F) as usize) << 14)
        | (((b[2] & 0x7F) as usize) << 7)
        | ((b[3] & 0x7F) as usize)
}

fn extract_id3v2_apic(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }
    let major = data[3];
    if major != 3 && major != 4 {
        return None;
    }
    let flags = data[5];
    let tag_size = decode_syncsafe_u32([data[6], data[7], data[8], data[9]]);
    let tag_end = 10usize.saturating_add(tag_size).min(data.len());
    let mut pos = 10usize;
    if (flags & 0x40) != 0 && pos.checked_add(4).is_some_and(|e| e <= tag_end) {
        let ext_len = if major == 4 {
            decode_syncsafe_u32([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
        } else {
            (u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize)
                .checked_add(4)?
        };
        pos = pos.checked_add(ext_len)?;
    }

    while pos.checked_add(10).is_some_and(|e| e <= tag_end) {
        let id = &data[pos..pos + 4];
        if id == [0, 0, 0, 0] {
            break;
        }
        let frame_size = if major == 4 {
            decode_syncsafe_u32([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
        } else {
            u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize
        };
        pos = pos.checked_add(10)?;
        let Some(frame_end) = pos.checked_add(frame_size) else {
            break;
        };
        if frame_size == 0 || frame_end > tag_end {
            break;
        }
        let body = &data[pos..frame_end];
        if id == b"APIC" && body.len() > 4 {
            let encoding = body[0];
            let rest = &body[1..];
            let mime_end = rest.iter().position(|&b| b == 0)?;
            // Skip MIME + NUL + picture_type (1 byte)
            let after_type = mime_end.checked_add(2)?;
            if after_type >= rest.len() {
                return None;
            }
            let desc_and_img = &rest[after_type..];
            let img_offset = if encoding == 1 || encoding == 2 {
                // UTF-16 double-NUL terminator aligned to 2-byte code units
                desc_and_img
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .position(|c| *c == [0, 0])
                    .and_then(|idx| idx.checked_mul(2)?.checked_add(2))?
            } else {
                desc_and_img.iter().position(|&b| b == 0)?.checked_add(1)?
            };
            if img_offset < desc_and_img.len() {
                return Some(&desc_and_img[img_offset..]);
            }
        }
        pos = frame_end;
    }
    None
}

fn extract_flac_picture(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 8 || &data[0..4] != b"fLaC" {
        return None;
    }
    let mut pos = 4usize;
    while pos.checked_add(4).is_some_and(|e| e <= data.len()) {
        let hdr = data[pos];
        let is_last = (hdr & 0x80) != 0;
        let block_type = hdr & 0x7F;
        let len = ((data[pos + 1] as usize) << 16)
            | ((data[pos + 2] as usize) << 8)
            | (data[pos + 3] as usize);
        pos = pos.checked_add(4)?;
        let Some(block_end) = pos.checked_add(len) else {
            break;
        };
        if block_end > data.len() {
            break;
        }
        if block_type == 6 && len >= 32 {
            let b = &data[pos..block_end];
            let mut off = 4usize; // skip picture_type
            let mime_len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
            off = off.checked_add(4)?.checked_add(mime_len)?;
            if off.checked_add(4).is_none_or(|e| e > b.len()) {
                return None;
            }
            let desc_len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
            off = off.checked_add(4)?.checked_add(desc_len)?.checked_add(16)?;
            if off.checked_add(4).is_none_or(|e| e > b.len()) {
                return None;
            }
            let pic_len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
            off = off.checked_add(4)?;
            let pic_end = off.checked_add(pic_len)?;
            if pic_len > 0 && pic_end <= b.len() {
                return Some(&b[off..pic_end]);
            }
        }
        pos = block_end;
        if is_last {
            break;
        }
    }
    None
}

#[cfg(target_os = "haiku")]
mod sys {
    use std::ffi::c_void;
    use std::os::raw::c_char;

    #[repr(C)]
    pub struct RenkuMediaInfo {
        pub has_video: i32,
        pub has_audio: i32,
        pub duration_us: i64,
        pub video_width: u32,
        pub video_height: u32,
        pub video_fps: f32,
        pub audio_sample_rate: u32,
        pub audio_channels: u32,
        pub codec_summary: [c_char; 128],
        pub title: [c_char; 256],
        pub artist: [c_char; 256],
    }

    #[repr(C)]
    pub struct RenkuMediaState {
        pub position_us: i64,
        pub duration_us: i64,
        pub playing: i32,
        pub finished: i32,
        pub volume: f32,
        pub rate: f32,
        pub frame_generation: u64,
        pub frame_width: u32,
        pub frame_height: u32,
    }

    const _: () = {
        #[cfg(target_pointer_width = "64")]
        assert!(std::mem::size_of::<RenkuMediaInfo>() == 680);
        #[cfg(target_pointer_width = "32")]
        assert!(std::mem::size_of::<RenkuMediaInfo>() == 676);
        assert!(std::mem::offset_of!(RenkuMediaInfo, duration_us) == 8);
        assert!(std::mem::offset_of!(RenkuMediaInfo, codec_summary) == 36);
        assert!(std::mem::offset_of!(RenkuMediaInfo, artist) == 420);

        assert!(std::mem::size_of::<RenkuMediaState>() == 48);
        assert!(std::mem::offset_of!(RenkuMediaState, playing) == 16);
        assert!(std::mem::offset_of!(RenkuMediaState, frame_generation) == 32);
    };

    unsafe extern "C" {
        pub fn renku_ql_media_open(
            path: *const c_char,
            max_video_dim: u32,
            out_info: *mut RenkuMediaInfo,
        ) -> *mut c_void;
        pub fn renku_ql_media_close(handle: *mut c_void);
        pub fn renku_ql_media_set_playing(handle: *mut c_void, playing: i32);
        pub fn renku_ql_media_seek(handle: *mut c_void, target_us: i64);
        pub fn renku_ql_media_set_volume(handle: *mut c_void, volume: f32);
        pub fn renku_ql_media_set_rate(handle: *mut c_void, rate: f32);
        pub fn renku_ql_media_poll_state(
            handle: *mut c_void,
            out_state: *mut RenkuMediaState,
        ) -> i32;
        pub fn renku_ql_media_copy_frame(
            handle: *mut c_void,
            last_gen: u64,
            out_bgra: *mut u8,
            out_cap: u32,
            out_w: *mut u32,
            out_h: *mut u32,
            out_gen: *mut u64,
        ) -> i32;
        pub fn renku_ql_media_copy_artwork(
            handle: *mut c_void,
            out_bgra: *mut u8,
            out_cap: u32,
            out_w: *mut u32,
            out_h: *mut u32,
        ) -> i32;
        pub fn renku_ql_media_shutdown_all_players();
    }
}

/// Synchronously stops and destroys all live `BSoundPlayer` instances before
/// `BApplication` / `BMediaRoster` teardown unmaps `BTimeSource`.
pub fn shutdown_all_media() {
    #[cfg(target_os = "haiku")]
    // SAFETY: `renku_ql_media_shutdown_all_players` locks the global C++ player
    // registry and synchronously tears down active `BSoundPlayer` instances.
    unsafe {
        sys::renku_ql_media_shutdown_all_players();
    }
}

#[cfg(target_os = "haiku")]
fn c_char_buf_to_string(buf: &[std::os::raw::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// RAII live Media Kit audio & video playback session.
pub struct MediaSession {
    #[cfg(target_os = "haiku")]
    handle: *mut std::ffi::c_void,
    pub info: MediaMetadata,
    #[cfg(target_os = "haiku")]
    last_frame_gen: u64,
    #[cfg(target_os = "haiku")]
    frame_scratch: Vec<u8>,
    #[cfg(not(target_os = "haiku"))]
    stub_position_us: std::sync::atomic::AtomicI64,
    #[cfg(not(target_os = "haiku"))]
    stub_playing: std::sync::atomic::AtomicBool,
    #[cfg(not(target_os = "haiku"))]
    stub_volume_bits: std::sync::atomic::AtomicU32,
    #[cfg(not(target_os = "haiku"))]
    stub_rate_bits: std::sync::atomic::AtomicU32,
}

// SAFETY: `RenkuMediaSession` in `cpp/media_player_bridge.cpp` owns its own
// `BMediaFile`, `BSoundPlayer`, and decode thread with internal mutex/atomic
// synchronization and has no caller-thread affinity, so transferring exclusive
// ownership from the decode worker thread to the UI thread is sound.
unsafe impl Send for MediaSession {}

impl MediaSession {
    /// Creates an in-memory host playback session for non-Haiku UI tests.
    #[cfg(not(target_os = "haiku"))]
    pub fn new_host_stub(info: MediaMetadata) -> Self {
        Self {
            info,
            stub_position_us: std::sync::atomic::AtomicI64::new(0),
            stub_playing: std::sync::atomic::AtomicBool::new(false),
            stub_volume_bits: std::sync::atomic::AtomicU32::new(1.0f32.to_bits()),
            stub_rate_bits: std::sync::atomic::AtomicU32::new(1.0f32.to_bits()),
        }
    }

    pub fn open(path: &Path) -> Option<Self> {
        #[cfg(target_os = "haiku")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;

            let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
            let mut raw_info = sys::RenkuMediaInfo {
                has_video: 0,
                has_audio: 0,
                duration_us: 0,
                video_width: 0,
                video_height: 0,
                video_fps: 0.0,
                audio_sample_rate: 0,
                audio_channels: 0,
                codec_summary: [0; 128],
                title: [0; 256],
                artist: [0; 256],
            };
            // SAFETY: `c_path` is NUL-terminated and `raw_info` is valid writable storage.
            let handle =
                unsafe { sys::renku_ql_media_open(c_path.as_ptr(), MAX_VIDEO_FRAME_DIM, &mut raw_info) };
            if handle.is_null() {
                return None;
            }
            let title_s = c_char_buf_to_string(&raw_info.title);
            let artist_s = c_char_buf_to_string(&raw_info.artist);
            let info = MediaMetadata {
                has_video: raw_info.has_video != 0,
                has_audio: raw_info.has_audio != 0,
                duration_us: raw_info.duration_us.max(0),
                video_width: raw_info.video_width,
                video_height: raw_info.video_height,
                video_fps: raw_info.video_fps,
                audio_sample_rate: raw_info.audio_sample_rate,
                audio_channels: raw_info.audio_channels,
                codec_summary: c_char_buf_to_string(&raw_info.codec_summary),
                title: (!title_s.is_empty()).then_some(title_s),
                artist: (!artist_s.is_empty()).then_some(artist_s),
            };
            Some(Self {
                handle,
                info,
                last_frame_gen: 0,
                frame_scratch: Vec::new(),
            })
        }
        #[cfg(not(target_os = "haiku"))]
        {
            let _ = path;
            None
        }
    }

    pub fn set_playing(&self, playing: bool) {
        #[cfg(target_os = "haiku")]
        // SAFETY: `self.handle` is a valid session owned by `self` until `Drop`.
        unsafe {
            sys::renku_ql_media_set_playing(self.handle, i32::from(playing));
        }
        #[cfg(not(target_os = "haiku"))]
        self.stub_playing
            .store(playing, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn seek_us(&self, target_us: i64) {
        #[cfg(target_os = "haiku")]
        // SAFETY: `self.handle` is a valid session owned by `self` until `Drop`.
        unsafe {
            sys::renku_ql_media_seek(self.handle, target_us.max(0));
        }
        #[cfg(not(target_os = "haiku"))]
        self.stub_position_us.store(
            target_us.clamp(0, self.info.duration_us.max(0)),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        #[cfg(target_os = "haiku")]
        // SAFETY: `self.handle` is a valid session owned by `self` until `Drop`.
        unsafe {
            sys::renku_ql_media_set_volume(self.handle, clamped);
        }
        #[cfg(not(target_os = "haiku"))]
        self.stub_volume_bits
            .store(clamped.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_rate(&self, rate: f32) {
        let clamped = if rate.is_finite() {
            rate.clamp(0.5, 2.0)
        } else {
            1.0
        };
        #[cfg(target_os = "haiku")]
        // SAFETY: `self.handle` is a valid session owned by `self` until `Drop`.
        unsafe {
            sys::renku_ql_media_set_rate(self.handle, clamped);
        }
        #[cfg(not(target_os = "haiku"))]
        self.stub_rate_bits
            .store(clamped.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn poll_state(&self) -> MediaPlaybackSnapshot {
        #[cfg(target_os = "haiku")]
        {
            let mut st = sys::RenkuMediaState {
                position_us: 0,
                duration_us: self.info.duration_us,
                playing: 0,
                finished: 0,
                volume: 1.0,
                rate: 1.0,
                frame_generation: 0,
                frame_width: 0,
                frame_height: 0,
            };
            // SAFETY: `self.handle` is live until `Drop`.
            let rc = unsafe { sys::renku_ql_media_poll_state(self.handle, &mut st) };
            if rc == 0 {
                return MediaPlaybackSnapshot {
                    position_us: st.position_us.max(0),
                    duration_us: st.duration_us.max(0),
                    playing: st.playing != 0,
                    finished: st.finished != 0,
                    volume: st.volume,
                    rate: st.rate,
                    frame_generation: st.frame_generation,
                    frame_width: st.frame_width,
                    frame_height: st.frame_height,
                };
            }
            return MediaPlaybackSnapshot::default();
        }
        #[cfg(not(target_os = "haiku"))]
        MediaPlaybackSnapshot {
            position_us: self
                .stub_position_us
                .load(std::sync::atomic::Ordering::Relaxed),
            duration_us: self.info.duration_us.max(0),
            playing: self.stub_playing.load(std::sync::atomic::Ordering::Relaxed),
            finished: false,
            volume: f32::from_bits(
                self.stub_volume_bits
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            rate: f32::from_bits(
                self.stub_rate_bits
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            frame_generation: 0,
            frame_width: 0,
            frame_height: 0,
        }
    }

    /// Copies the latest decoded BGRA video frame only when a newer frame is available.
    pub fn take_new_video_frame(&mut self) -> Option<DecodedImage> {
        #[cfg(target_os = "haiku")]
        {
            let cap = (MAX_VIDEO_FRAME_DIM as usize) * (MAX_VIDEO_FRAME_DIM as usize) * 4;
            if self.frame_scratch.len() < cap {
                self.frame_scratch.resize(cap, 0);
            }
            let mut out_w: u32 = 0;
            let mut out_h: u32 = 0;
            let mut out_gen: u64 = 0;
            // SAFETY: scratch buffer has `cap` writable bytes matching `out_cap`.
            let rc = unsafe {
                sys::renku_ql_media_copy_frame(
                    self.handle,
                    self.last_frame_gen,
                    self.frame_scratch.as_mut_ptr(),
                    cap as u32,
                    &mut out_w,
                    &mut out_h,
                    &mut out_gen,
                )
            };
            if rc == 1 && out_w > 0 && out_h > 0 {
                let used = (out_w as usize)
                    .checked_mul(out_h as usize)?
                    .checked_mul(4)?;
                if used <= self.frame_scratch.len() {
                    self.last_frame_gen = out_gen;
                    return Some(DecodedImage {
                        width: out_w,
                        height: out_h,
                        bgra: self.frame_scratch[..used].to_vec(),
                        translator_name: self.info.codec_summary.clone(),
                    });
                }
            }
        }
        None
    }

    /// Copies embedded album artwork decoded from an audio container's attached-picture track.
    pub fn copy_embedded_artwork(&self) -> Option<DecodedImage> {
        #[cfg(target_os = "haiku")]
        {
            let cap = (MAX_COVER_ART_DIM as usize) * (MAX_COVER_ART_DIM as usize) * 4;
            let mut buf = vec![0u8; cap];
            let mut out_w: u32 = 0;
            let mut out_h: u32 = 0;
            // SAFETY: `buf` has `cap` writable bytes.
            let rc = unsafe {
                sys::renku_ql_media_copy_artwork(
                    self.handle,
                    buf.as_mut_ptr(),
                    cap as u32,
                    &mut out_w,
                    &mut out_h,
                )
            };
            if rc == 1 && out_w > 0 && out_h > 0 {
                let used = (out_w as usize)
                    .checked_mul(out_h as usize)?
                    .checked_mul(4)?;
                if used <= buf.len() {
                    buf.truncate(used);
                    return Some(DecodedImage {
                        width: out_w,
                        height: out_h,
                        bgra: buf,
                        translator_name: "Embedded Artwork".to_string(),
                    });
                }
            }
        }
        None
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        #[cfg(target_os = "haiku")]
        // SAFETY: `self.handle` was returned by `renku_ql_media_open` and is nulled out once closed.
        unsafe {
            if !self.handle.is_null() {
                sys::renku_ql_media_close(self.handle);
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_media_timestamps_and_short_durations() {
        assert_eq!(format_media_timestamp(0), "00:00");
        assert_eq!(format_media_timestamp(-5_000_000), "00:00");
        assert_eq!(format_media_timestamp(2_000_000), "00:02");
        assert_eq!(format_media_timestamp(65_000_000), "01:05");
        assert_eq!(format_media_timestamp(3_723_000_000), "1:02:03");

        assert_eq!(format_short_duration(0), "0:00");
        assert_eq!(format_short_duration(2_000_000), "0:02");
        assert_eq!(format_short_duration(125_000_000), "2:05");
        assert_eq!(format_short_duration(3_723_000_000), "1:02:03");
    }

    #[test]
    fn playback_controls_handle_skip_scrub_mute_and_speed_cycling() {
        let mut ctrl = MediaControlsState::new(90_000_000); // 1:30
        assert_eq!(ctrl.speed_rate(), 1.0);
        assert_eq!(ctrl.speed_label(), "1×");
        assert!(!ctrl.muted);
        assert!((ctrl.effective_volume() - 1.0).abs() < 1e-5);

        // Skip forward / backward clamps cleanly
        assert_eq!(ctrl.skip_target_us(4_000_000, -15_000_000), 0);
        assert_eq!(ctrl.skip_target_us(80_000_000, 15_000_000), 90_000_000);
        assert_eq!(ctrl.skip_target_us(20_000_000, 15_000_000), 35_000_000);

        // Scrub fraction handles bounds & degenerate widths safely
        assert!((scrub_fraction(150.0, 100.0, 200.0) - 0.25).abs() < 1e-5);
        assert_eq!(scrub_fraction(50.0, 100.0, 200.0), 0.0);
        assert_eq!(scrub_fraction(400.0, 100.0, 200.0), 1.0);
        assert_eq!(scrub_fraction(120.0, 100.0, 0.0), 0.0);
        assert_eq!(scrub_fraction(f32::NAN, 100.0, 200.0), 0.0);

        // Volume + mute toggle remembers previous volume
        ctrl.set_volume(0.65);
        assert!((ctrl.effective_volume() - 0.65).abs() < 1e-5);
        ctrl.toggle_mute();
        assert!(ctrl.muted);
        assert_eq!(ctrl.effective_volume(), 0.0);
        ctrl.toggle_mute();
        assert!(!ctrl.muted);
        assert!((ctrl.effective_volume() - 0.65).abs() < 1e-5);

        // Speed cycles through standard steps and wraps back to 1x
        assert_eq!(ctrl.cycle_speed(), 1.25);
        assert_eq!(ctrl.speed_label(), "1.25×");
        assert_eq!(ctrl.cycle_speed(), 1.5);
        assert_eq!(ctrl.cycle_speed(), 2.0);
        assert_eq!(ctrl.cycle_speed(), 0.5);
        assert_eq!(ctrl.cycle_speed(), 1.0);
    }

    #[test]
    fn extracts_embedded_id3v2_apic_cover_art_to_bgra() {
        // Synthesize a minimal valid 4x4 PNG and embed it in an ID3v2.3 APIC frame
        let mut png_bytes = Vec::new();
        {
            let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([0x20, 0x80, 0xE0, 0xFF]));
            let mut cursor = std::io::Cursor::new(&mut png_bytes);
            img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        }
        let mut frame_body = Vec::new();
        frame_body.push(0x00); // text encoding ISO-8859-1
        frame_body.extend_from_slice(b"image/png\0");
        frame_body.push(0x03); // front cover
        frame_body.push(0x00); // empty description NUL
        frame_body.extend_from_slice(&png_bytes);

        let frame_size = (frame_body.len() as u32).to_be_bytes();
        let tag_body_len = 10 + frame_body.len();
        let syncsafe = [
            ((tag_body_len >> 21) & 0x7F) as u8,
            ((tag_body_len >> 14) & 0x7F) as u8,
            ((tag_body_len >> 7) & 0x7F) as u8,
            (tag_body_len & 0x7F) as u8,
        ];
        let mut mp3 = Vec::new();
        mp3.extend_from_slice(b"ID3");
        mp3.extend_from_slice(&[3, 0, 0]); // ID3v2.3.0 flags=0
        mp3.extend_from_slice(&syncsafe);
        mp3.extend_from_slice(b"APIC");
        mp3.extend_from_slice(&frame_size);
        mp3.extend_from_slice(&[0, 0]); // frame flags
        mp3.extend_from_slice(&frame_body);

        let cover = extract_embedded_cover_art_from_bytes(&mp3)
            .expect("valid ID3v2 APIC PNG must decode");
        assert_eq!(cover.width, 4);
        assert_eq!(cover.height, 4);
        // RGBA (0x20, 0x80, 0xE0, 0xFF) -> BGRA (0xE0, 0x80, 0x20, 0xFF)
        assert_eq!(&cover.bgra[0..4], &[0xE0, 0x80, 0x20, 0xFF]);

        // Truncated/garbage bytes and u32::MAX overflow sizes must return None without panicking.
        assert!(extract_embedded_cover_art_from_bytes(b"ID3\x03\x00\x00\x00\x00\x00\x05APIC").is_none());
        assert!(extract_embedded_cover_art_from_bytes(b"not an audio tag").is_none());

        // QL-H1: ID3v2.3 frame_size = u32::MAX and ext_len = u32::MAX must not overflow on 32-bit.
        let overflow_id3 = [
            b'I', b'D', b'3', 3, 0, 0x40, 0, 0, 0, 40, // flags=ext header
            0xFF, 0xFF, 0xFF, 0xFF, // ext_len = u32::MAX
            b'A', b'P', b'I', b'C', 0xFF, 0xFF, 0xFF, 0xFF, 0, 0,
        ];
        assert!(extract_id3v2_apic(&overflow_id3).is_none());
        let overflow_id3_frame = [
            b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 30,
            b'A', b'P', b'I', b'C', 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0,
        ];
        assert!(extract_id3v2_apic(&overflow_id3_frame).is_none());

        // QL-H1: FLAC PICTURE pic_len = u32::MAX must not overflow.
        let mut overflow_flac = Vec::from(&b"fLaC"[..]);
        overflow_flac.extend_from_slice(&[0x86, 0x00, 0x00, 36]); // last block, type=6, len=36
        overflow_flac.extend_from_slice(&[0u8; 32]); // picture_type + zero lens + 16B dims
        overflow_flac.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // pic_len = u32::MAX
        assert!(extract_flac_picture(&overflow_flac).is_none());

        // Large embedded JPEG cover art decodes via fast DCT-scaled BGRA path.
        let mut jpg_bytes = Vec::new();
        {
            let img = image::RgbImage::from_pixel(1024, 512, image::Rgb([220, 100, 40]));
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
                .unwrap();
        }
        let mut jpg_frame = Vec::new();
        jpg_frame.push(0x00);
        jpg_frame.extend_from_slice(b"image/jpeg\0");
        jpg_frame.push(0x03);
        jpg_frame.push(0x00);
        jpg_frame.extend_from_slice(&jpg_bytes);
        let jf_size = (jpg_frame.len() as u32).to_be_bytes();
        let jtag_len = 10 + jpg_frame.len();
        let jsync = [
            ((jtag_len >> 21) & 0x7F) as u8,
            ((jtag_len >> 14) & 0x7F) as u8,
            ((jtag_len >> 7) & 0x7F) as u8,
            (jtag_len & 0x7F) as u8,
        ];
        let mut mp3_jpg = Vec::new();
        mp3_jpg.extend_from_slice(b"ID3");
        mp3_jpg.extend_from_slice(&[3, 0, 0]);
        mp3_jpg.extend_from_slice(&jsync);
        mp3_jpg.extend_from_slice(b"APIC");
        mp3_jpg.extend_from_slice(&jf_size);
        mp3_jpg.extend_from_slice(&[0, 0]);
        mp3_jpg.extend_from_slice(&jpg_frame);

        let jcover = extract_embedded_cover_art_from_bytes(&mp3_jpg)
            .expect("valid ID3v2 APIC JPEG must decode");
        assert_eq!((jcover.width, jcover.height), (MAX_COVER_ART_DIM, 256));
        assert!((jcover.bgra[0] as i16 - 40).abs() <= 6);
        assert!((jcover.bgra[1] as i16 - 100).abs() <= 6);
        assert!((jcover.bgra[2] as i16 - 220).abs() <= 6);
        assert_eq!(jcover.bgra[3], 255);
    }
}
