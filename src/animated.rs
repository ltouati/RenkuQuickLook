// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Multi-frame animated GIF and WebP decoding with strict memory/frame caps
//! and deterministic frame-delay timing.

use crate::bridge::{DecodedImage, read_regular_file_bounded, rgba_to_bgra_in_place};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, Limits};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_ANIMATED_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_ANIMATED_FRAMES: usize = 120;
pub const MAX_ANIMATED_DIM: u32 = 768;
/// Hard source dimension cap before decoding animated frames (prevents 16 GiB GIF/WebP bombs).
pub const MAX_ANIMATED_SOURCE_DIM: u32 = 4096;
pub const MAX_ANIMATED_SOURCE_PIXELS: u64 = 8_000_000;
pub const MAX_ANIMATED_FRAME_ALLOC_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_ANIMATED_TOTAL_BYTES: usize = 48 * 1024 * 1024;
pub const MIN_FRAME_DELAY_MS: u32 = 20;
pub const DEFAULT_FRAME_DELAY_MS: u32 = 100;
pub const MAX_FRAME_DELAY_MS: u32 = 5_000;

#[derive(Debug, Clone)]
pub struct AnimatedSequence {
    pub frames: Vec<Arc<DecodedImage>>,
    pub delays_ms: Vec<u32>,
    pub original_dims: (u32, u32),
    pub format_label: String,
}

/// Normalizes GIF/WebP frame delays following standard browser/OS convention:
/// zero or sub-20 ms delays default to 100 ms; excessively long delays clamp to 5 s.
pub fn normalize_frame_delay_ms(raw_ms: u32) -> u32 {
    if raw_ms < MIN_FRAME_DELAY_MS {
        DEFAULT_FRAME_DELAY_MS
    } else {
        raw_ms.min(MAX_FRAME_DELAY_MS)
    }
}

/// Maps `elapsed_ms` into a looping frame index across `delays_ms`.
pub fn frame_index_for_elapsed(delays_ms: &[u32], elapsed_ms: u64) -> usize {
    if delays_ms.is_empty() {
        return 0;
    }
    let total_ms: u64 = delays_ms
        .iter()
        .map(|&d| u64::from(d.max(MIN_FRAME_DELAY_MS)))
        .sum();
    if total_ms == 0 {
        return 0;
    }
    let mut t = elapsed_ms % total_ms;
    for (idx, &d) in delays_ms.iter().enumerate() {
        let dur = u64::from(d.max(MIN_FRAME_DELAY_MS));
        if t < dur {
            return idx;
        }
        t -= dur;
    }
    0
}

fn collect_frames(
    raw_frames: impl Iterator<Item = image::ImageResult<Frame>>,
    format_label: &str,
    cancel: &AtomicBool,
) -> Option<AnimatedSequence> {
    let mut frames = Vec::new();
    let mut delays_ms = Vec::new();
    let mut total_bytes = 0usize;
    let mut original_dims = (0u32, 0u32);

    for item in raw_frames {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if frames.len() >= MAX_ANIMATED_FRAMES {
            break;
        }
        let Ok(frame) = item else {
            break;
        };
        let (num, den) = frame.delay().numer_denom_ms();
        let raw_ms = num.checked_div(den).unwrap_or(0);
        let delay = normalize_frame_delay_ms(raw_ms);

        let rgba = frame.into_buffer();
        let (ow, oh) = rgba.dimensions();
        if ow == 0 || oh == 0 {
            continue;
        }
        if original_dims == (0, 0) {
            original_dims = (ow, oh);
        }
        let scaled = if ow > MAX_ANIMATED_DIM || oh > MAX_ANIMATED_DIM {
            DynamicImage::ImageRgba8(rgba)
                .thumbnail(MAX_ANIMATED_DIM, MAX_ANIMATED_DIM)
                .to_rgba8()
        } else {
            rgba
        };
        let (w, h) = scaled.dimensions();
        let mut bgra = scaled.into_raw();
        let frame_bytes = bgra.len();
        if total_bytes.saturating_add(frame_bytes) > MAX_ANIMATED_TOTAL_BYTES {
            break;
        }
        rgba_to_bgra_in_place(&mut bgra);
        total_bytes += frame_bytes;
        frames.push(Arc::new(DecodedImage {
            width: w,
            height: h,
            bgra,
            translator_name: format_label.to_string(),
        }));
        delays_ms.push(delay);
    }

    // Single-frame GIF/WebP falls back to static ImageProvider (0% idle CPU).
    if frames.len() <= 1 || original_dims == (0, 0) {
        return None;
    }

    Some(AnimatedSequence {
        frames,
        delays_ms,
        original_dims,
        format_label: format_label.to_string(),
    })
}

fn animated_decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_ANIMATED_SOURCE_DIM);
    limits.max_image_height = Some(MAX_ANIMATED_SOURCE_DIM);
    limits.max_alloc = Some(MAX_ANIMATED_FRAME_ALLOC_BYTES);
    limits
}

fn dimensions_within_animated_budget(w: u32, h: u32) -> bool {
    w > 0
        && h > 0
        && w <= MAX_ANIMATED_SOURCE_DIM
        && h <= MAX_ANIMATED_SOURCE_DIM
        && u64::from(w).saturating_mul(u64::from(h)) <= MAX_ANIMATED_SOURCE_PIXELS
}

/// Decodes a multi-frame GIF or animated WebP into bounded BGRA frames.
/// Returns `None` for non-animated / single-frame / oversized / corrupt files.
pub fn decode_animated_image(
    path: &Path,
    ext: &str,
    size_bytes: u64,
    cancel: &AtomicBool,
) -> Option<AnimatedSequence> {
    if size_bytes == 0 || size_bytes > MAX_ANIMATED_FILE_BYTES || cancel.load(Ordering::Acquire) {
        return None;
    }
    let is_gif = ext.eq_ignore_ascii_case("gif");
    let is_webp = ext.eq_ignore_ascii_case("webp");
    if !is_gif && !is_webp {
        return None;
    }

    let raw = read_regular_file_bounded(path, MAX_ANIMATED_FILE_BYTES)?;
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    decode_animated_bytes(&raw, is_gif, cancel)
}

pub fn decode_animated_bytes(
    raw: &[u8],
    is_gif: bool,
    cancel: &AtomicBool,
) -> Option<AnimatedSequence> {
    if raw.is_empty() || (raw.len() as u64) > MAX_ANIMATED_FILE_BYTES || cancel.load(Ordering::Acquire)
    {
        return None;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let limits = animated_decoder_limits();
        if is_gif {
            let mut decoder = GifDecoder::new(Cursor::new(raw)).ok()?;
            let (w, h) = decoder.dimensions();
            if !dimensions_within_animated_budget(w, h) {
                return None;
            }
            decoder.set_limits(limits).ok()?;
            collect_frames(decoder.into_frames(), "Animated GIF", cancel)
        } else {
            let mut decoder = WebPDecoder::new(Cursor::new(raw)).ok()?;
            let (w, h) = decoder.dimensions();
            if !dimensions_within_animated_budget(w, h) || !decoder.has_animation() {
                return None;
            }
            decoder.set_limits(limits).ok()?;
            collect_frames(decoder.into_frames(), "Animated WebP", cancel)
        }
    }))
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, Rgba, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn normalizes_zero_and_tiny_gif_delays_to_browser_standard() {
        assert_eq!(normalize_frame_delay_ms(0), DEFAULT_FRAME_DELAY_MS);
        assert_eq!(normalize_frame_delay_ms(10), DEFAULT_FRAME_DELAY_MS);
        assert_eq!(normalize_frame_delay_ms(19), DEFAULT_FRAME_DELAY_MS);
        assert_eq!(normalize_frame_delay_ms(20), 20);
        assert_eq!(normalize_frame_delay_ms(50), 50);
        assert_eq!(normalize_frame_delay_ms(10_000), 5_000);
    }

    #[test]
    fn maps_elapsed_time_to_looping_frame_index() {
        let delays = [100u32, 200, 100];
        assert_eq!(frame_index_for_elapsed(&delays, 0), 0);
        assert_eq!(frame_index_for_elapsed(&delays, 99), 0);
        assert_eq!(frame_index_for_elapsed(&delays, 100), 1);
        assert_eq!(frame_index_for_elapsed(&delays, 299), 1);
        assert_eq!(frame_index_for_elapsed(&delays, 300), 2);
        assert_eq!(frame_index_for_elapsed(&delays, 400), 0); // loops cleanly
        assert_eq!(frame_index_for_elapsed(&delays, 550), 1);
        assert_eq!(frame_index_for_elapsed(&[], 50), 0);
    }

    #[test]
    fn decodes_multiframe_gif_to_bgra_and_rejects_static_single_frame_gif() {
        let dir = std::env::temp_dir().join("renku_ql_anim_gif_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Multi-frame GIF: red frame (80 ms) + blue frame (120 ms)
        let anim_path = dir.join("two_frames.gif");
        let mut buf = Cursor::new(Vec::new());
        {
            let mut enc = GifEncoder::new(&mut buf);
            enc.set_repeat(Repeat::Infinite).unwrap();
            let f1 = Frame::from_parts(
                RgbaImage::from_pixel(8, 8, Rgba([240, 20, 20, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(80, 1),
            );
            let f2 = Frame::from_parts(
                RgbaImage::from_pixel(8, 8, Rgba([20, 20, 240, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(120, 1),
            );
            enc.encode_frames([f1, f2]).unwrap();
        }
        let bytes = buf.into_inner();
        std::fs::write(&anim_path, &bytes).unwrap();

        let cancel = AtomicBool::new(false);
        let seq = decode_animated_image(&anim_path, "gif", bytes.len() as u64, &cancel)
            .expect("2-frame GIF must decode as AnimatedSequence");
        assert_eq!(seq.frames.len(), 2);
        assert_eq!(seq.delays_ms.len(), 2);
        assert_eq!(seq.original_dims, (8, 8));
        // Frame 0 in BGRA: R high, B low
        assert!(seq.frames[0].bgra[2] > 200 && seq.frames[0].bgra[0] < 40);
        // Frame 1 in BGRA: B high, R low
        assert!(seq.frames[1].bgra[0] > 200 && seq.frames[1].bgra[2] < 40);

        // Single-frame GIF must return None so static ImageProvider handles it at 0% idle CPU
        let static_path = dir.join("one_frame.gif");
        let mut sbuf = Cursor::new(Vec::new());
        {
            let mut enc = GifEncoder::new(&mut sbuf);
            let f1 = Frame::from_parts(
                RgbaImage::from_pixel(8, 8, Rgba([10, 200, 10, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            );
            enc.encode_frames([f1]).unwrap();
        }
        let sbytes = sbuf.into_inner();
        std::fs::write(&static_path, &sbytes).unwrap();
        assert!(decode_animated_image(&static_path, "gif", sbytes.len() as u64, &cancel).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_gif_65535_decompression_bomb_before_allocating_frames() {
        // Minimal GIF89a header declaring 65535x65535 canvas (16 GiB uncompressed!).
        let bomb_gif: &[u8] = &[
            b'G', b'I', b'F', b'8', b'9', b'a', // header
            0xFF, 0xFF, // logical width = 65535
            0xFF, 0xFF, // logical height = 65535
            0x80, 0x00, 0x00, // global color table flag (2 colors)
            0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, // GCT
            0x2C, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, // image descriptor
            0x02, 0x02, 0x44, 0x01, 0x00, // LZW data
            0x3B, // trailer
        ];
        let cancel = AtomicBool::new(false);
        assert!(decode_animated_bytes(bomb_gif, true, &cancel).is_none());
    }
}
